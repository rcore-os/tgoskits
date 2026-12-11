#![cfg(feature = "host-test")]

use ax_runtime as _;
use axfs_backends::memory::tmpfs;
use axfs_ng_vfs::{
    AccessPolicy, AllowAllPolicy, CreateAttr, CreateSpec, DentryPosition, DetachedMount, Location,
    MountNamespace, MountOptions, Mountpoint, NodePermission, ObservedUnlinkError, PinnedLocation,
    TerminalAncestor, TerminalAscent, TerminalComponent, TerminalMountAscent, TerminalPathScope,
    TerminalPathStep, TerminalSlotError, UnlinkOutcome, UnmountKind, VfsDomain, VfsError,
    VfsResult,
};
use axfs_ramfs::{MemoryFs, MemoryKind};

const ATTR: CreateAttr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0);

#[test]
fn observed_unlink_selects_the_exact_backing_binding() {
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
    assert!(matches!(
        root.unlink_observed("slot", &observed, false),
        Err(ObservedUnlinkError::Reobserve)
    ));
    assert!(dir.lookup("slot").unwrap().ptr_eq(&replacement));

    let namespace = MountNamespace::from_location(&root);
    let location = root.lookup_no_follow("slot").unwrap();
    let during_pin = ParentPolicy(|_: &Location, _: NodePermission| {
        assert!(matches!(
            root.unlink_observed("slot", &replacement, false),
            Err(ObservedUnlinkError::Rejected(VfsError::ResourceBusy))
        ));
        assert!(dir.lookup("slot").unwrap().ptr_eq(&replacement));
        Ok(())
    });
    let pin = namespace
        .terminal_observation(&root, "slot", Some(&location))
        .unwrap()
        .pin_existing(&during_pin)
        .unwrap();

    assert!(matches!(
        root.unlink_observed("slot", &replacement, false),
        Ok(UnlinkOutcome::Removed(Ok(())))
    ));
    assert!(matches!(dir.lookup("slot"), Err(VfsError::NotFound)));
    assert!(!pin.entry().is_linked());
    assert!(root.lookup_no_follow("alias").unwrap().ptr_eq(&alias));

    let target = root.create("covered", CreateSpec::Directory, ATTR).unwrap();
    let backing = dir.lookup("covered").unwrap();
    let covering = target.mount(&tmpfs()).unwrap().root_location();
    assert!(matches!(
        root.unlink_observed("covered", covering.entry(), true),
        Err(ObservedUnlinkError::Reobserve)
    ));
    assert!(matches!(
        root.unlink_observed("covered", &backing, true),
        Err(ObservedUnlinkError::Rejected(VfsError::ResourceBusy))
    ));
    assert!(root.lookup_no_follow("covered").unwrap().ptr_eq(&covering));
    covering.unmount().unwrap();
    assert!(matches!(
        root.unlink_observed("covered", &backing, true),
        Ok(UnlinkOutcome::Removed(Ok(())))
    ));
}

#[test]
fn relative_link_walk_reserves_its_bindings_through_terminal_creation() {
    use core::cell::Cell;

    let root = Mountpoint::new_root(&tmpfs()).root_location();
    let a = root.create("a", CreateSpec::Directory, ATTR).unwrap();
    let b = a.create("b", CreateSpec::Directory, ATTR).unwrap();
    let stay = root
        .create("stay", CreateSpec::Symlink { target: "." }, ATTR)
        .unwrap();
    let link = root
        .create("link", CreateSpec::Symlink { target: "a/b" }, ATTR)
        .unwrap();
    let namespace = MountNamespace::from_location(&root);
    let scope = TerminalPathScope::namespace_root(&namespace, &root, "stay/stay/link/new").unwrap();
    let follow = |name, expected: &Location| {
        let component = TerminalComponent::lookup(&root, name).unwrap();
        assert!(component.location().ptr_eq(expected));
        component.read_ordinary_symlink(&scope).unwrap().unwrap()
    };
    let first = follow("stay", &stay);
    let second = follow("stay", &stay);
    let target = follow("link", &link);
    assert_eq!(first.target(), ".");
    assert_eq!(target.target(), "a/b");
    let mut names = target.target().split('/');
    let first_dir = TerminalComponent::lookup(&root, names.next().unwrap())
        .unwrap()
        .into_directory_edge()
        .unwrap();
    let second_dir = TerminalComponent::lookup(first_dir.child(), names.next().unwrap())
        .unwrap()
        .into_directory_edge()
        .unwrap();
    assert!(second_dir.child().ptr_eq(&b));
    let trace = [
        TerminalPathStep::Follow(first),
        scope
            .observe_directory_check(&root, axfs_ng_vfs::path::PathDirectoryRequirement::Search)
            .unwrap(),
        TerminalPathStep::Follow(second),
        scope
            .observe_directory_check(&root, axfs_ng_vfs::path::PathDirectoryRequirement::Search)
            .unwrap(),
        TerminalPathStep::Follow(target),
        TerminalPathStep::Descend(first_dir),
        TerminalPathStep::Descend(second_dir),
    ];
    let observed = |name| namespace.terminal_observation(&b, name, None).unwrap();
    let no_policy = ParentPolicy(|_: &Location, _: NodePermission| {
        panic!("a different suffix or request cannot reach mutation policy")
    });
    assert_eq!(
        observed("other")
            .with_path_steps(&scope, &trace)
            .create_missing(ATTR, &no_policy)
            .unwrap_err(),
        TerminalSlotError::Reobserve,
    );
    let other_scope =
        TerminalPathScope::namespace_root(&namespace, &root, "stay/stay/link/new").unwrap();
    assert_eq!(
        observed("new")
            .with_path_steps(&other_scope, &trace)
            .create_missing(ATTR, &no_policy)
            .unwrap_err(),
        TerminalSlotError::Reobserve,
    );
    root.rename("link", &root, "renamed").unwrap();
    assert_eq!(
        observed("new")
            .with_path_steps(&scope, &trace)
            .create_missing(ATTR, &no_policy)
            .unwrap_err(),
        TerminalSlotError::Reobserve,
    );
    assert!(matches!(b.lookup_no_follow("new"), Err(VfsError::NotFound)));
    root.rename("renamed", &root, "link").unwrap();

    let calls = Cell::new(0);
    let during_create = ParentPolicy(|parent: &Location, _: NodePermission| {
        calls.set(calls.get() + 1);
        assert!(parent.ptr_eq(&b));
        assert_eq!(root.unlink("stay", false), Err(VfsError::ResourceBusy));
        assert_eq!(root.unlink("link", false), Err(VfsError::ResourceBusy));
        assert_eq!(
            root.rename("a", &root, "moved"),
            Err(VfsError::ResourceBusy)
        );
        assert!(matches!(
            b.create("new", CreateSpec::Regular, ATTR),
            Err(VfsError::ResourceBusy)
        ));
        Ok(())
    });
    let installed = observed("new")
        .with_path_steps(&scope, &trace)
        .create_missing(ATTR, &during_create)
        .unwrap();
    assert_eq!(calls.get(), 1);
    assert!(
        installed
            .location()
            .ptr_eq(&b.lookup_no_follow("new").unwrap())
    );
    assert!(matches!(
        b.lookup_no_follow("other"),
        Err(VfsError::NotFound)
    ));
    root.unlink("stay", false).unwrap();
    root.unlink("link", false).unwrap();
}

#[test]
fn in_root_absolute_link_uses_the_selected_root_and_keeps_prior_bindings() {
    let namespace_root = Mountpoint::new_root(&tmpfs()).root_location();
    let logical = namespace_root
        .create("logical", CreateSpec::Directory, ATTR)
        .unwrap();
    let other = namespace_root
        .create("landing", CreateSpec::Directory, ATTR)
        .unwrap();
    let landing = logical
        .create("landing", CreateSpec::Directory, ATTR)
        .unwrap();
    let via = logical.create("via", CreateSpec::Directory, ATTR).unwrap();
    let link = via
        .create("link", CreateSpec::Symlink { target: "/landing" }, ATTR)
        .unwrap();
    let namespace = MountNamespace::from_location(&namespace_root);
    let pin = PinnedLocation::new(logical.clone()).unwrap();
    let selected = namespace.observe_terminal_start(&pin).unwrap();
    let relative_only =
        TerminalPathScope::observed_start(selected.clone(), "via/link/new").unwrap();
    assert!(matches!(
        TerminalComponent::lookup(&via, "link")
            .unwrap()
            .read_ordinary_symlink(&relative_only)
            .unwrap()
            .unwrap()
            .into_in_root_step(&logical),
        Err(TerminalSlotError::Unsupported)
    ));

    let scope = TerminalPathScope::in_root(selected, "via/link/new").unwrap();
    let down_via = TerminalAncestor::lookup(&logical, "via").unwrap();
    let component = TerminalComponent::lookup(down_via.child(), "link").unwrap();
    assert!(component.location().ptr_eq(&link));
    let read = component.read_ordinary_symlink(&scope).unwrap().unwrap();
    assert_eq!(read.target(), "/landing");
    let target = read.target().to_owned();
    let down_landing =
        TerminalAncestor::lookup(pin.location(), target.strip_prefix('/').unwrap()).unwrap();
    let trace = [
        TerminalPathStep::Descend(down_via),
        read.into_in_root_step(pin.location()).unwrap(),
        TerminalPathStep::Descend(down_landing),
    ];
    let during_create = ParentPolicy(|parent: &Location, _: NodePermission| {
        assert!(parent.ptr_eq(&landing));
        assert_eq!(
            logical.rename("via", &logical, "moved"),
            Err(VfsError::ResourceBusy)
        );
        assert_eq!(via.unlink("link", false), Err(VfsError::ResourceBusy));
        Ok(())
    });
    let installed = namespace
        .terminal_observation(&landing, "new", None)
        .unwrap()
        .with_path_steps(&scope, &trace)
        .create_missing(ATTR, &during_create)
        .unwrap();
    assert!(
        installed
            .location()
            .ptr_eq(&landing.lookup_no_follow("new").unwrap())
    );
    assert!(matches!(
        other.lookup_no_follow("new"),
        Err(VfsError::NotFound)
    ));
}

#[test]
fn in_root_parent_clamp_keeps_the_selected_root_after_returning_to_it() {
    let root = Mountpoint::new_root(&tmpfs()).root_location();
    let logical = root.create("logical", CreateSpec::Directory, ATTR).unwrap();
    let visited = logical
        .create("visited", CreateSpec::Directory, ATTR)
        .unwrap();
    let namespace = MountNamespace::from_location(&root);
    let pin = PinnedLocation::new(logical.clone()).unwrap();
    let selected = namespace.observe_terminal_start(&pin).unwrap();
    let relative_only =
        TerminalPathScope::observed_start(selected.clone(), "visited/../../new").unwrap();
    assert!(relative_only.observe_root_clamp(&logical).is_none());

    let scope = TerminalPathScope::in_root(selected, "visited/../../new").unwrap();
    assert!(scope.observe_root_clamp(&visited).is_none());
    let down = TerminalAncestor::lookup(&logical, "visited").unwrap();
    let (actual_parent, up) = TerminalAscent::lookup(down.child(), Some(&down));
    let actual_parent = actual_parent.unwrap();
    assert!(actual_parent.ptr_eq(pin.location()));
    let trace = [
        TerminalPathStep::Descend(down),
        TerminalPathStep::Ascend(up.unwrap()),
        scope.observe_root_clamp(&actual_parent).unwrap(),
    ];
    let during_create = ParentPolicy(|parent: &Location, _: NodePermission| {
        assert!(parent.ptr_eq(&logical));
        assert_eq!(
            logical.rename("visited", &logical, "renamed"),
            Err(VfsError::ResourceBusy)
        );
        Ok(())
    });
    let installed = namespace
        .terminal_observation(&logical, "new", None)
        .unwrap()
        .with_path_steps(&scope, &trace)
        .create_missing(ATTR, &during_create)
        .unwrap();
    assert!(
        installed
            .location()
            .ptr_eq(&logical.lookup_no_follow("new").unwrap())
    );
    assert!(matches!(
        root.lookup_no_follow("new"),
        Err(VfsError::NotFound)
    ));
}

#[test]
fn terminal_parent_step_reverses_the_observed_descent_and_keeps_it_reserved() {
    let root = Mountpoint::new_root(&tmpfs()).root_location();
    let a = root.create("a", CreateSpec::Directory, ATTR).unwrap();
    let b = a.create("b", CreateSpec::Directory, ATTR).unwrap();
    let c = a.create("c", CreateSpec::Directory, ATTR).unwrap();
    let namespace = MountNamespace::from_location(&root);
    let scope = TerminalPathScope::namespace_root(&namespace, &root, "a/b/../c/new").unwrap();
    let down_a = TerminalAncestor::lookup(&root, "a").unwrap();
    let down_b = TerminalAncestor::lookup(down_a.child(), "b").unwrap();

    // The ordinary parent is still a, but the old b edge is not what this
    // parent operation consumed after the name changed.
    a.rename("b", &a, "renamed").unwrap();
    let (parent, ascent) = TerminalAscent::lookup(down_b.child(), Some(&down_b));
    assert!(parent.unwrap().ptr_eq(&a));
    assert!(ascent.is_none());
    a.rename("renamed", &a, "b").unwrap();

    assert!(down_b.child().ptr_eq(&b));
    let (parent, ascent) = TerminalAscent::lookup(down_b.child(), Some(&down_b));
    let down_c = TerminalAncestor::lookup(&parent.unwrap(), "c").unwrap();
    assert!(down_c.child().ptr_eq(&c));
    let trace = [
        TerminalPathStep::Descend(down_a),
        TerminalPathStep::Descend(down_b),
        TerminalPathStep::Ascend(ascent.unwrap()),
        TerminalPathStep::Descend(down_c),
    ];
    let during_create = ParentPolicy(|parent: &Location, _: NodePermission| {
        assert!(parent.ptr_eq(&c));
        assert_eq!(a.rename("b", &a, "renamed"), Err(VfsError::ResourceBusy));
        Ok(())
    });
    let installed = namespace
        .terminal_observation(&c, "new", None)
        .unwrap()
        .with_path_steps(&scope, &trace)
        .create_missing(ATTR, &during_create)
        .unwrap();
    assert!(
        installed
            .location()
            .ptr_eq(&c.lookup_no_follow("new").unwrap())
    );
    a.rename("b", &a, "renamed").unwrap();
}

#[test]
fn terminal_crossing_reserves_the_selected_stack_and_each_filesystems_names() {
    let root = Mountpoint::new_root(&tmpfs()).root_location();
    let context = root.create("context", CreateSpec::Directory, ATTR).unwrap();
    let prefix = context
        .create("prefix", CreateSpec::Directory, ATTR)
        .unwrap();
    let backing = prefix.create("mnt", CreateSpec::Directory, ATTR).unwrap();
    let alternate = root
        .create("alternate", CreateSpec::Directory, ATTR)
        .unwrap();
    let middle = backing.mount(&tmpfs()).unwrap();
    let upper = middle.root_location().mount(&tmpfs()).unwrap();
    let sub = upper
        .root_location()
        .create("sub", CreateSpec::Directory, ATTR)
        .unwrap();
    let namespace = MountNamespace::from_location(&root);
    let pinned = PinnedLocation::new(context.clone()).unwrap();
    let start = namespace.observe_terminal_start(&pinned).unwrap();
    let scope = TerminalPathScope::observed_start(start, "prefix/mnt/sub/new").unwrap();
    let prefix_step = TerminalComponent::lookup(&context, "prefix").unwrap();
    let picked = TerminalComponent::lookup(prefix_step.location(), "mnt").unwrap();
    assert!(picked.location().ptr_eq(&upper.root_location()));
    let sub_step = TerminalComponent::lookup(picked.location(), "sub").unwrap();
    assert!(sub_step.location().ptr_eq(&sub));
    let crossing = picked.into_path_step().unwrap();
    assert!(matches!(&crossing, TerminalPathStep::CrossMount(_)));
    let trace = [
        prefix_step.into_path_step().unwrap(),
        crossing,
        sub_step.into_path_step().unwrap(),
    ];
    let observed = || namespace.terminal_observation(&sub, "new", None).unwrap();
    let no_policy = ParentPolicy(|_: &Location, _: NodePermission| {
        panic!("changed mount evidence or terminal slot must not reach policy")
    });

    // The same terminal directory remains reachable in the namespace,
    // but the top layer is no longer the one selected at the old mount slot.
    upper.move_to(&alternate).unwrap();
    assert!(
        root.lookup_no_follow("alternate")
            .unwrap()
            .lookup_no_follow("sub")
            .unwrap()
            .ptr_eq(&sub)
    );
    assert_eq!(
        observed()
            .with_path_steps(&scope, &trace)
            .create_missing(ATTR, &no_policy)
            .unwrap_err(),
        TerminalSlotError::Reobserve,
    );
    assert!(matches!(
        sub.lookup_no_follow("new"),
        Err(VfsError::NotFound)
    ));
    upper.move_to(&middle.root_location()).unwrap();

    // Losing the terminal race must release both earlier name reservations
    // and the physical mount reservations.
    sub.create("new", CreateSpec::Regular, ATTR).unwrap();
    assert_eq!(
        observed()
            .with_path_steps(&scope, &trace)
            .create_missing(ATTR, &no_policy)
            .unwrap_err(),
        TerminalSlotError::Reobserve,
    );
    context.rename("prefix", &context, "renamed").unwrap();
    context.rename("renamed", &context, "prefix").unwrap();
    upper.move_to(&alternate).unwrap();
    upper.move_to(&middle.root_location()).unwrap();
    sub.unlink("new", false).unwrap();

    let during_create = ParentPolicy(|parent: &Location, _: NodePermission| {
        assert!(parent.ptr_eq(&sub));
        assert_eq!(upper.move_to(&alternate), Err(VfsError::ResourceBusy));
        assert_eq!(
            context.rename("prefix", &context, "renamed"),
            Err(VfsError::ResourceBusy)
        );
        assert_eq!(
            upper
                .root_location()
                .rename("sub", &upper.root_location(), "renamed"),
            Err(VfsError::ResourceBusy)
        );
        Ok(())
    });
    let installed = observed()
        .with_path_steps(&scope, &trace)
        .create_missing(ATTR, &during_create)
        .unwrap();
    assert!(
        installed
            .location()
            .ptr_eq(&sub.lookup_no_follow("new").unwrap())
    );
}

#[test]
fn terminal_ancestor_chain_reserves_backing_slots_and_mount_covers() {
    let filesystem = tmpfs();
    let root = Mountpoint::new_root(&filesystem).root_location();
    let a = root.create("a", CreateSpec::Directory, ATTR).unwrap();
    let b = a.create("b", CreateSpec::Directory, ATTR).unwrap();
    let c = b.create("c", CreateSpec::Directory, ATTR).unwrap();
    let other = root.create("other", CreateSpec::Directory, ATTR).unwrap();
    let source = other.create("source", CreateSpec::Regular, ATTR).unwrap();
    let namespace = MountNamespace::from_location(&root);

    let (visible, edge) = TerminalAncestor::lookup_component(&root, "a").unwrap();
    assert!(visible.ptr_eq(&a));
    assert!(edge.unwrap().child().ptr_eq(&visible));
    let link = other
        .create("symlink", CreateSpec::Symlink { target: "source" }, ATTR)
        .unwrap();
    for (name, expected) in [("source", &source), ("symlink", &link)] {
        let (visible, edge) = TerminalAncestor::lookup_component(&other, name).unwrap();
        assert!(visible.ptr_eq(expected));
        assert!(edge.is_none());
    }
    assert!(matches!(
        TerminalAncestor::lookup_component(&other, "absent"),
        Err(TerminalSlotError::Rejected(VfsError::NotFound))
    ));

    let walk = || {
        let a = TerminalAncestor::lookup(&root, "a").unwrap();
        let b = TerminalAncestor::lookup(a.child(), "b").unwrap();
        let c = TerminalAncestor::lookup(b.child(), "c").unwrap();
        [a, b, c]
    };
    let trace = walk();
    let create = |name| namespace.terminal_observation(&c, name, None).unwrap();
    let no_policy = ParentPolicy(|_: &Location, _: NodePermission| {
        panic!("an unverified chain cannot reach policy")
    });

    root.rename("a", &other, "moved").unwrap();
    assert_eq!(
        create("stale")
            .with_ancestors(&root, &trace)
            .create_missing(ATTR, &no_policy)
            .unwrap_err(),
        TerminalSlotError::Reobserve,
    );
    assert!(matches!(
        c.lookup_no_follow("stale"),
        Err(VfsError::NotFound)
    ));
    other.rename("moved", &root, "a").unwrap();

    let trace = walk();
    assert_eq!(
        create("incomplete")
            .with_ancestors(&root, &trace[1..])
            .create_missing(ATTR, &no_policy)
            .unwrap_err(),
        TerminalSlotError::Reobserve,
    );
    let incoming = tmpfs();
    let cover = b.mount(&incoming).unwrap().root_location();
    assert_eq!(
        create("covered")
            .with_ancestors(&root, &trace)
            .create_missing(ATTR, &no_policy)
            .unwrap_err(),
        TerminalSlotError::Reobserve,
    );
    assert!(matches!(
        c.lookup_no_follow("covered"),
        Err(VfsError::NotFound)
    ));
    cover.detach_mount().unwrap();

    // A live trace does not depend on the strong cache after eviction.
    root.entry().as_dir().unwrap().clear_cached_entries();
    let during_create = ParentPolicy(|_: &Location, _: NodePermission| {
        assert_eq!(
            create("different-slot")
                .with_ancestors(&root, &trace)
                .create_missing(ATTR, &no_policy)
                .unwrap_err(),
            TerminalSlotError::Rejected(VfsError::ResourceBusy),
        );
        assert!(matches!(
            c.lookup_no_follow("different-slot"),
            Err(VfsError::NotFound)
        ));
        assert_eq!(
            root.rename("a", &other, "moved"),
            Err(VfsError::ResourceBusy)
        );
        assert_eq!(b.unlink("c", true), Err(VfsError::ResourceBusy));
        assert_eq!(
            a.create("b", CreateSpec::Directory, ATTR).unwrap_err(),
            VfsError::ResourceBusy
        );
        assert_eq!(a.link("b", &source).unwrap_err(), VfsError::ResourceBusy);
        assert_eq!(b.mount(&incoming).unwrap_err(), VfsError::ResourceBusy);
        assert!(root.lookup_no_follow("a").unwrap().ptr_eq(&a));
        assert!(a.lookup_no_follow("b").unwrap().ptr_eq(&b));
        assert!(b.lookup_no_follow("c").unwrap().ptr_eq(&c));
        assert!(matches!(
            other.lookup_no_follow("moved"),
            Err(VfsError::NotFound)
        ));
        other.create("unrelated", CreateSpec::Regular, ATTR)?;
        Ok(())
    });
    let created = create("created")
        .with_ancestors(&root, &trace)
        .create_missing(ATTR, &during_create)
        .unwrap();
    assert!(c.lookup_no_follow("created").unwrap().ptr_eq(&created));
    let pinned = namespace
        .terminal_observation(&c, "created", Some(&created))
        .unwrap()
        .with_ancestors(&root, &trace)
        .pin_existing(&AllowAllPolicy)
        .unwrap();
    assert!(pinned.ptr_eq(&created));
    root.rename("a", &other, "moved").unwrap();
    assert!(other.lookup_no_follow("moved").unwrap().ptr_eq(&a));
    let cover = b.mount(&incoming).unwrap().root_location();
    let (visible, edge) = TerminalAncestor::lookup_component(&a, "b").unwrap();
    assert!(visible.ptr_eq(&cover));
    assert!(edge.is_none());
    assert!(matches!(
        TerminalAncestor::lookup(&a, "b"),
        Err(TerminalSlotError::Unsupported)
    ));
    cover.detach_mount().unwrap();
}

#[test]
fn terminal_selected_start_reserves_its_binding_and_direct_cover() {
    let root = Mountpoint::new_root(&tmpfs()).root_location();
    let parent = root.create("parent", CreateSpec::Directory, ATTR).unwrap();
    let start = parent.create("start", CreateSpec::Directory, ATTR).unwrap();
    let replacement = parent
        .create("replacement", CreateSpec::Directory, ATTR)
        .unwrap();
    let alias_slot = root.create("alias", CreateSpec::Directory, ATTR).unwrap();
    let alias = alias_slot
        .bind_mount(&parent, false)
        .unwrap()
        .root_location();
    assert!(
        alias
            .lookup_no_follow("start")
            .unwrap()
            .entry()
            .ptr_eq(start.entry())
    );
    let pin = PinnedLocation::new(start.clone()).unwrap();
    let namespace = MountNamespace::from_location(&root);
    let observed = namespace.observe_terminal_start(&pin).unwrap();
    let incoming = tmpfs();
    let no_policy = ParentPolicy(|_: &Location, _: NodePermission| {
        panic!("an invalid logical start cannot reach policy")
    });

    assert!(matches!(
        namespace
            .terminal_observation(&parent, "wrong-parent", None)
            .unwrap()
            .with_observed_start(observed.clone(), &[])
            .create_missing(ATTR, &no_policy),
        Err(TerminalSlotError::Reobserve)
    ));
    assert!(matches!(
        parent.lookup_no_follow("wrong-parent"),
        Err(VfsError::NotFound)
    ));

    // The start is still empty when policy runs. An overwrite through the
    // bind alias must be blocked by the reservation, not by directory contents.
    let during_empty = ParentPolicy(|directory: &Location, mask: NodePermission| {
        assert!(directory.ptr_eq(&start));
        assert_eq!(mask.bits(), 0o3);
        assert_eq!(
            alias.rename("replacement", &alias, "start"),
            Err(VfsError::ResourceBusy)
        );
        assert_eq!(
            alias.rename("start", &alias, "moved"),
            Err(VfsError::ResourceBusy)
        );
        assert_eq!(start.mount(&incoming).unwrap_err(), VfsError::ResourceBusy);
        assert!(
            alias
                .lookup_no_follow("replacement")
                .unwrap()
                .entry()
                .ptr_eq(replacement.entry())
        );
        Ok(())
    });
    let created = namespace
        .terminal_observation(&start, "direct", None)
        .unwrap()
        .with_observed_start(observed.clone(), &[])
        .create_missing(ATTR, &during_empty)
        .unwrap();
    assert!(start.lookup_no_follow("direct").unwrap().ptr_eq(&created));
    assert!(parent.lookup_no_follow("start").unwrap().ptr_eq(&start));

    let child = start.create("child", CreateSpec::Directory, ATTR).unwrap();
    let edges = [TerminalAncestor::lookup(&start, "child").unwrap()];
    // An earlier rename of the exact selected object does not change the
    // logical root, and admission must not resolve its old spelling.
    parent.rename("start", &parent, "moved").unwrap();
    parent.create("start", CreateSpec::Directory, ATTR).unwrap();
    let during_descent = ParentPolicy(|directory: &Location, _: NodePermission| {
        assert!(directory.ptr_eq(&child));
        assert_eq!(start.mount(&incoming).unwrap_err(), VfsError::ResourceBusy);
        assert_eq!(
            alias.rename("moved", &alias, "elsewhere"),
            Err(VfsError::ResourceBusy)
        );
        Ok(())
    });
    let created = namespace
        .terminal_observation(&child, "nested", None)
        .unwrap()
        .with_observed_start(observed.clone(), &edges)
        .create_missing(ATTR, &during_descent)
        .unwrap();
    assert!(child.lookup_no_follow("nested").unwrap().ptr_eq(&created));
    assert!(parent.lookup_no_follow("moved").unwrap().ptr_eq(&start));
    assert!(matches!(
        parent
            .lookup_no_follow("start")
            .unwrap()
            .lookup_no_follow("child"),
        Err(VfsError::NotFound)
    ));

    let cover = start.mount(&incoming).unwrap().root_location();
    assert!(matches!(
        namespace.observe_terminal_start(&pin),
        Err(TerminalSlotError::Unsupported)
    ));
    for (directory, chain) in [(&start, &[][..]), (&child, &edges[..])] {
        assert!(matches!(
            namespace
                .terminal_observation(directory, "covered", None)
                .unwrap()
                .with_observed_start(observed.clone(), chain)
                .create_missing(ATTR, &no_policy),
            Err(TerminalSlotError::Reobserve)
        ));
        assert!(matches!(
            directory.lookup_no_follow("covered"),
            Err(VfsError::NotFound)
        ));
    }
    assert!(matches!(
        cover.lookup_no_follow("covered"),
        Err(VfsError::NotFound)
    ));
    cover.unmount().unwrap();
}

#[test]
fn covered_terminal_start_keeps_the_pinned_backing_and_reserves_its_cover() {
    let root = Mountpoint::new_root(&tmpfs()).root_location();
    let start = root.create("start", CreateSpec::Directory, ATTR).unwrap();
    let inner = start.create("inner", CreateSpec::Directory, ATTR).unwrap();
    let original = start.create("file", CreateSpec::Regular, ATTR).unwrap();
    let alternate = root
        .create("alternate", CreateSpec::Directory, ATTR)
        .unwrap();
    let pin = PinnedLocation::new(start.clone()).unwrap();
    let cover = start.mount(&tmpfs()).unwrap().root_location();
    let covered_file = cover.create("file", CreateSpec::Regular, ATTR).unwrap();
    assert!(root.lookup_no_follow("start").unwrap().ptr_eq(&cover));

    let namespace = MountNamespace::from_location(&root);
    let observed = namespace.observe_terminal_covered_start(&pin).unwrap();
    assert!(observed.location().ptr_eq(&start));
    let during_pin = ParentPolicy(|directory: &Location, mask: NodePermission| {
        assert!(directory.ptr_eq(&start));
        assert_eq!(mask.bits(), 0o1);
        assert_eq!(
            cover.mountpoint().move_to(&alternate),
            Err(VfsError::ResourceBusy)
        );
        assert_eq!(cover.detach_mount(), Err(VfsError::ResourceBusy));
        assert_eq!(cover.mount(&tmpfs()).unwrap_err(), VfsError::ResourceBusy);
        Ok(())
    });
    let pinned_file = namespace
        .terminal_observation(&start, "file", Some(&original))
        .unwrap()
        .with_observed_covered_start(&observed, &[])
        .pin_existing(&during_pin)
        .unwrap();
    assert!(pinned_file.location().ptr_eq(&original));
    assert!(!pinned_file.location().ptr_eq(&covered_file));

    let edges = [TerminalAncestor::lookup(observed.location(), "inner").unwrap()];
    let during_create = ParentPolicy(|directory: &Location, mask: NodePermission| {
        assert!(directory.ptr_eq(&inner));
        assert_eq!(mask.bits(), 0o3);
        assert_eq!(cover.detach_mount(), Err(VfsError::ResourceBusy));
        Ok(())
    });
    let installed = namespace
        .terminal_observation(&inner, "new", None)
        .unwrap()
        .with_observed_covered_start(&observed, &edges)
        .create_missing(ATTR, &during_create)
        .unwrap();
    assert!(
        installed
            .location()
            .ptr_eq(&inner.lookup_no_follow("new").unwrap())
    );
    assert!(matches!(
        cover.lookup_no_follow("inner"),
        Err(VfsError::NotFound)
    ));

    // An observation does not keep an old attachment reserved after use.
    cover.mountpoint().move_to(&alternate).unwrap();
    let no_policy = ParentPolicy(|_: &Location, _: NodePermission| {
        panic!("the old cover must be rejected before reaching policy")
    });
    assert_eq!(
        namespace
            .terminal_observation(&start, "file", Some(&original))
            .unwrap()
            .with_observed_covered_start(&observed, &[])
            .pin_existing(&no_policy)
            .unwrap_err(),
        TerminalSlotError::Reobserve,
    );
    assert!(pinned_file.location().ptr_eq(&original));
}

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
            create()
                .create_missing(
                    ATTR,
                    &ParentPolicy(|_: &Location, _: NodePermission| {
                        panic!("a reserved name cannot reach policy")
                    }),
                )
                .unwrap_err(),
            TerminalSlotError::Rejected(VfsError::ResourceBusy),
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
    let ns = MountNamespace::from_location(&root);
    let before_shadow = ns
        .terminal_observation(&root, "bad-entry", Some(&backing))
        .unwrap();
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
    assert_eq!(
        before_shadow.pin_existing(&AllowAllPolicy).unwrap_err(),
        TerminalSlotError::Reobserve,
    );
    let skip_policy = ParentPolicy(|_: &Location, _: NodePermission| {
        panic!("a transient shadow cannot reach the policy callback")
    });
    let capability = ns
        .terminal_observation(&root, "bad-entry", Some(&transient))
        .unwrap()
        .pin_existing(&skip_policy)
        .unwrap_err();

    root.mountpoint().set_readonly(false).unwrap();
    let deny = ParentPolicy(|_: &Location, _: NodePermission| Err(VfsError::OperationNotSupported));
    let policy = ns
        .terminal_observation(&root, "denied", None)
        .unwrap()
        .create_missing(ATTR, &deny)
        .unwrap_err();
    assert_eq!(
        policy,
        TerminalSlotError::Rejected(VfsError::OperationNotSupported)
    );
    assert!(matches!(
        root.lookup_no_follow("denied"),
        Err(VfsError::NotFound)
    ));
    assert_eq!(capability, TerminalSlotError::Unsupported);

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

#[test]
fn terminal_create_protects_its_mount_lineage_and_cover_slots() {
    let filesystem = tmpfs();
    let root = Mountpoint::new_root(&filesystem).root_location();
    let old_slot = root.create("old", CreateSpec::Directory, ATTR).unwrap();
    let new_slot = root.create("new", CreateSpec::Directory, ATTR).unwrap();
    let unrelated = root.create("other", CreateSpec::Directory, ATTR).unwrap();
    let outer = old_slot.mount(&tmpfs()).unwrap().root_location();
    let inner_slot = outer.create("inner", CreateSpec::Directory, ATTR).unwrap();
    let inner = inner_slot.mount(&tmpfs()).unwrap().root_location();
    let parent = inner.create("parent", CreateSpec::Directory, ATTR).unwrap();
    let put_old = inner
        .create("put-old", CreateSpec::Directory, ATTR)
        .unwrap();
    let namespace = MountNamespace::from_location(&root);
    let incoming = tmpfs();
    let create = |name| namespace.terminal_observation(&parent, name, None).unwrap();

    let during_create = ParentPolicy(|_: &Location, _: NodePermission| {
        assert_eq!(
            outer.move_mount(&new_slot),
            Err(VfsError::ResourceBusy),
            "moving a mount ancestor escaped the terminal reservation",
        );
        assert_eq!(outer.detach_mount(), Err(VfsError::ResourceBusy));
        assert_eq!(
            root.mountpoint().pivot_mount(inner.mountpoint(), &put_old),
            Err(VfsError::ResourceBusy),
        );
        assert_eq!(root.mount(&incoming).unwrap_err(), VfsError::ResourceBusy);
        assert_eq!(parent.mount(&incoming).unwrap_err(), VfsError::ResourceBusy);
        assert!(root.lookup_no_follow("old").unwrap().ptr_eq(&outer));
        assert!(root.lookup_no_follow("new").unwrap().ptr_eq(&new_slot));
        assert!(outer.lookup_no_follow("inner").unwrap().ptr_eq(&inner));
        assert!(inner.lookup_no_follow("parent").unwrap().ptr_eq(&parent));
        unrelated
            .mount(&incoming)
            .unwrap()
            .root_location()
            .unmount()?;
        Ok(())
    });
    let installed = create("created")
        .create_missing(ATTR, &during_create)
        .unwrap();
    assert!(
        parent
            .lookup_no_follow("created")
            .unwrap()
            .ptr_eq(&installed)
    );
    drop(installed);

    let plan = inner
        .mountpoint()
        .plan_unmount(UnmountKind::Normal)
        .unwrap();
    assert_eq!(
        create("too-late")
            .create_missing(ATTR, &AllowAllPolicy)
            .unwrap_err(),
        TerminalSlotError::Rejected(VfsError::ResourceBusy),
    );
    assert!(matches!(
        parent.lookup_no_follow("too-late"),
        Err(VfsError::NotFound)
    ));
    drop(plan);
    create("after-plan")
        .create_missing(ATTR, &AllowAllPolicy)
        .unwrap();
    outer.move_mount(&new_slot).unwrap();
    assert!(root.lookup_no_follow("new").unwrap().ptr_eq(&outer));
    outer.detach_mount().unwrap();
}

#[test]
fn terminal_namespace_root_observation_requires_the_same_root_after_pivot() {
    let root = Mountpoint::new_root(&tmpfs()).root_location();
    let namespace = MountNamespace::from_location(&root);
    root.create("work", CreateSpec::Directory, ATTR).unwrap();
    let edges = [TerminalAncestor::lookup(&root, "work").unwrap()];
    let parent = edges[0].child();
    let scoped = namespace
        .terminal_observation(parent, "stale", None)
        .unwrap()
        .with_namespace_root_ancestors(&root, &edges);
    let ordinary = namespace
        .terminal_observation(parent, "ordinary", None)
        .unwrap()
        .with_ancestors(&root, &edges);

    let new_root = root
        .create("next", CreateSpec::Directory, ATTR)
        .unwrap()
        .mount(&tmpfs())
        .unwrap()
        .root_location();
    let put_old = new_root.create("old", CreateSpec::Directory, ATTR).unwrap();
    root.mountpoint()
        .pivot_mount(new_root.mountpoint(), &put_old)
        .unwrap();
    assert!(new_root.lookup_no_follow("old").unwrap().ptr_eq(&root));

    let no_policy = ParentPolicy(|_: &Location, _: NodePermission| {
        panic!("a stale namespace root reached create policy");
    });
    assert_eq!(
        scoped.create_missing(ATTR, &no_policy).unwrap_err(),
        TerminalSlotError::Reobserve,
    );
    assert!(matches!(
        parent.lookup_no_follow("stale"),
        Err(VfsError::NotFound)
    ));

    // An ordinary mount-root walk did not require the mount to remain the
    // namespace root, so the now-attached old mount still supports it.
    let ordinary = ordinary.create_missing(ATTR, &AllowAllPolicy).unwrap();
    assert!(
        parent
            .lookup_no_follow("ordinary")
            .unwrap()
            .ptr_eq(&ordinary)
    );

    new_root
        .create("work", CreateSpec::Directory, ATTR)
        .unwrap();
    let edges = [TerminalAncestor::lookup(&new_root, "work").unwrap()];
    let parent = edges[0].child();
    let fresh = namespace
        .terminal_observation(parent, "fresh", None)
        .unwrap()
        .with_namespace_root_ancestors(&new_root, &edges)
        .create_missing(ATTR, &AllowAllPolicy)
        .unwrap();
    assert!(parent.lookup_no_follow("fresh").unwrap().ptr_eq(&fresh));
}

#[test]
fn terminal_receiver_conflict_does_not_publish_a_propagated_mount() {
    // Propagation still checks topology changes during its unlocked lookup.
    // Give this test its own domain so a busy result cannot come from another test.
    let domain = VfsDomain::new();
    let ramfs = || {
        MemoryFs::create_with_ordered_names(&domain, MemoryKind::Ramfs, |_, _| {
            unreachable!("the propagation test creates only directories")
        })
        .0
    };
    let source = Mountpoint::new_root(&ramfs()).root_location();
    let receiver = Mountpoint::new_root(&ramfs()).root_location();
    let selected = receiver
        .create("slot", CreateSpec::Directory, ATTR)
        .unwrap();
    source.mountpoint().set_shared();
    receiver
        .mountpoint()
        .join_shared_group(source.mountpoint())
        .unwrap();
    let namespace = MountNamespace::from_location(&receiver);
    let filesystem = ramfs();
    let during_pin = ParentPolicy(|_: &Location, _: NodePermission| {
        assert_eq!(
            source.mount(&filesystem).unwrap_err(),
            VfsError::ResourceBusy,
            "a protected receiver must reject the whole propagation",
        );
        assert!(!source.is_mountpoint());
        assert!(!receiver.is_mountpoint());
        Ok(())
    });
    namespace
        .terminal_observation(&receiver, "slot", Some(&selected))
        .unwrap()
        .pin_existing(&during_pin)
        .unwrap();
    source.mount(&filesystem).unwrap();
    assert!(source.is_mountpoint());
    assert!(receiver.is_mountpoint());
}

#[test]
fn terminal_mount_ascent_returns_to_the_receiving_namespace() {
    let domain = VfsDomain::new();
    let directory_fs = || {
        MemoryFs::create_with_ordered_names(&domain, MemoryKind::Ramfs, |_, _| {
            unreachable!("this test only opens directories")
        })
        .0
    };
    let source = Mountpoint::new_root(&directory_fs()).root_location();
    let receiver = Mountpoint::new_root(&directory_fs()).root_location();
    let attachment = source
        .create("volume", CreateSpec::Directory, ATTR)
        .unwrap();
    receiver
        .create("volume", CreateSpec::Directory, ATTR)
        .unwrap();
    let landing = receiver
        .create("landing", CreateSpec::Directory, ATTR)
        .unwrap();
    source.mountpoint().set_shared();
    receiver
        .mountpoint()
        .join_shared_group(source.mountpoint())
        .unwrap();
    let origin = attachment.mount(&directory_fs()).unwrap().root_location();
    let namespace = MountNamespace::from_location(&receiver);
    let scope =
        TerminalPathScope::namespace_root(&namespace, &receiver, "volume/../landing").unwrap();
    let crossing = TerminalComponent::lookup(&receiver, "volume").unwrap();
    assert!(crossing.location().is_root_of_mount());
    assert!(crossing.location().entry().ptr_eq(origin.entry()));
    assert!(!crossing.location().ptr_eq(&origin));
    let (returned, ascent) = TerminalMountAscent::lookup(crossing.location());
    assert!(returned.unwrap().ptr_eq(&receiver));

    let trace = [
        crossing.into_path_step().unwrap(),
        TerminalPathStep::AscendMount(ascent.unwrap()),
    ];
    let pinned = namespace
        .terminal_observation(&receiver, "landing", Some(&landing))
        .unwrap()
        .with_path_steps(&scope, &trace)
        .pin_existing(&AllowAllPolicy)
        .unwrap();
    assert!(pinned.location().ptr_eq(&landing));
}

#[test]
fn terminal_admission_does_not_certify_an_anonymous_ancestor_after_pivot() {
    let handle = DetachedMount::new(&tmpfs(), "anonymous", MountOptions::default());
    let old_root = handle.root_location();
    let ns = MountNamespace::from_location(&old_root);
    let new_slot = old_root
        .create("new-root", CreateSpec::Directory, ATTR)
        .unwrap();
    let new_root = new_slot.mount(&tmpfs()).unwrap().root_location();
    let put_old = new_root
        .create("put-old", CreateSpec::Directory, ATTR)
        .unwrap();
    let child_slot = old_root
        .create("child", CreateSpec::Directory, ATTR)
        .unwrap();
    let child = child_slot.mount(&tmpfs()).unwrap().root_location();
    old_root
        .mountpoint()
        .pivot_mount(new_root.mountpoint(), &put_old)
        .unwrap();

    assert!(
        new_root
            .lookup_no_follow("put-old")
            .unwrap()
            .ptr_eq(&old_root)
    );
    assert_eq!(
        ns.terminal_observation(&child, "not-created", None)
            .unwrap()
            .create_missing(ATTR, &AllowAllPolicy)
            .unwrap_err(),
        TerminalSlotError::Unsupported,
    );
    assert!(matches!(
        child.lookup_no_follow("not-created"),
        Err(VfsError::NotFound)
    ));

    let attach_at = new_root
        .create("attached", CreateSpec::Directory, ATTR)
        .unwrap();
    let attached = DetachedMount::new(&tmpfs(), "attached", MountOptions::default());
    let still_owned = attached.root_location();
    still_owned
        .mountpoint()
        .attach_detached(&attach_at)
        .unwrap();
    assert_eq!(
        ns.terminal_observation(&still_owned, "not-created", None)
            .unwrap()
            .create_missing(ATTR, &AllowAllPolicy)
            .unwrap_err(),
        TerminalSlotError::Unsupported,
    );
    let before_cover = ns
        .terminal_observation(&still_owned, "not-created", None)
        .unwrap();
    let cover = still_owned.mount(&tmpfs()).unwrap().root_location();
    assert_eq!(
        before_cover
            .create_missing(ATTR, &AllowAllPolicy)
            .unwrap_err(),
        TerminalSlotError::Reobserve,
    );
    cover.detach_mount().unwrap();
    still_owned.detach_mount().unwrap();
    attached.attach(&attach_at).unwrap();
    let attached_root = new_root.lookup_no_follow("attached").unwrap();
    ns.terminal_observation(&attached_root, "created", None)
        .unwrap()
        .create_missing(ATTR, &AllowAllPolicy)
        .unwrap();
    drop(handle);
    assert!(attached_root.lookup_no_follow("created").is_ok());
}

#[test]
fn native_name_lease_arbitrates_alias_writers_and_releases_its_slot() {
    use axfs_ng_vfs::MetadataUpdate;

    let root = Mountpoint::new_root(&tmpfs()).root_location();
    let directory = root
        .create("directory", CreateSpec::Directory, ATTR)
        .unwrap();
    let at = root.create("alias", CreateSpec::Directory, ATTR).unwrap();
    let alias = at.bind_mount(&directory, false).unwrap().root_location();
    let source = directory
        .create("source", CreateSpec::Regular, ATTR)
        .unwrap();
    // Hard-link admission compares mount identities before native name claims.
    // Exercise contention within the alias, not a cross-mount link request.
    let alias_source = alias.lookup_no_follow("source").unwrap();
    let lease = directory
        .observe_native_missing("new")
        .unwrap()
        .unwrap()
        .reserve()
        .unwrap();
    // The native owner also arbitrates callers outside the VFS name gate.
    assert!(matches!(
        alias
            .entry()
            .as_dir()
            .unwrap()
            .inner()
            .mut_ops()
            .unwrap()
            .create(
                axfs_ng_vfs::path::ValidatedName::parse("new").unwrap(),
                CreateSpec::Regular,
                ATTR,
            ),
        Err(VfsError::ResourceBusy)
    ));
    alias.mountpoint().set_readonly(true).unwrap();
    assert!(matches!(
        alias.create_transient_mount_dir("new", ATTR.permission, 0, 0),
        Err(VfsError::ResourceBusy)
    ));
    alias.mountpoint().set_readonly(false).unwrap();
    assert!(matches!(
        alias.create("new", CreateSpec::Regular, ATTR),
        Err(VfsError::ResourceBusy)
    ));
    assert!(matches!(
        alias.link("new", &alias_source),
        Err(VfsError::ResourceBusy)
    ));
    assert_eq!(
        alias.rename("source", &alias, "new"),
        Err(VfsError::ResourceBusy)
    );
    assert!(
        directory
            .lookup_no_follow("source")
            .unwrap()
            .ptr_eq(&source)
    );
    assert_eq!(
        directory.update_metadata(MetadataUpdate {
            owner: Some((1, 1)),
            ..Default::default()
        }),
        Err(VfsError::ResourceBusy)
    );
    // A logical name claim does not freeze other names in the directory.
    alias.create("other", CreateSpec::Regular, ATTR).unwrap();
    let (installed, status) = lease.create_regular(ATTR).unwrap();
    status.unwrap();
    assert!(
        directory
            .lookup_no_follow("new")
            .unwrap()
            .ptr_eq(&installed)
    );
    assert_eq!(alias.unlink("new", false), Err(VfsError::ResourceBusy));
    assert!(matches!(
        alias.create("new", CreateSpec::Regular, ATTR),
        Err(VfsError::ResourceBusy)
    ));
    drop(lease);
    alias.unlink("new", false).unwrap();
    alias.rename("source", &alias, "new").unwrap();
    assert!(directory.lookup_no_follow("new").unwrap().ptr_eq(&source));

    let discarded = directory
        .observe_native_missing("unused")
        .unwrap()
        .unwrap()
        .reserve()
        .unwrap();
    drop(discarded);
    alias.create("unused", CreateSpec::Regular, ATTR).unwrap();
}

#[test]
fn native_expected_entries_and_alias_roles_keep_exact_shared_claims() {
    use axfs_ng_vfs::{MetadataUpdate, NativeNameLeases, XattrSetMode};

    let root = Mountpoint::new_root(&tmpfs()).root_location();
    let directory = root
        .create("directory", CreateSpec::Directory, ATTR)
        .unwrap();
    let at = root.create("alias", CreateSpec::Directory, ATTR).unwrap();
    let alias = at.bind_mount(&directory, false).unwrap().root_location();
    let observation = root
        .observe_native_name("directory", Some(&directory))
        .unwrap()
        .unwrap();
    let mut names = NativeNameLeases::new();
    let expected = names.reserve(&observation).unwrap();
    assert_eq!(
        directory.update_metadata(MetadataUpdate {
            owner: Some((1, 1)),
            ..Default::default()
        }),
        Err(VfsError::ResourceBusy)
    );
    assert_eq!(
        root.rename("directory", &root, "moved"),
        Err(VfsError::ResourceBusy)
    );
    assert_eq!(
        directory.set_xattr(b"user.source", b"frozen", XattrSetMode::Upsert),
        Err(VfsError::ResourceBusy)
    );
    let first = names
        .reserve(&directory.observe_native_missing("new").unwrap().unwrap())
        .unwrap();
    let second = names
        .reserve(&alias.observe_native_missing("new").unwrap().unwrap())
        .unwrap();
    let (installed, status) = first.create_regular(ATTR).unwrap();
    status.unwrap();
    assert!(
        alias
            .lookup_no_follow("new")
            .unwrap()
            .entry()
            .ptr_eq(installed.entry())
    );
    // Each role retains its own physical mount relation despite deduplication.
    assert!(matches!(alias.unmount(), Err(VfsError::ResourceBusy)));
    drop((first, second, expected, names));
    directory.unlink("new", false).unwrap();
    root.rename("directory", &root, "moved").unwrap();
    directory
        .set_xattr(b"user.source", b"released", XattrSetMode::Upsert)
        .unwrap();
}

// This observes the preparation/publication boundary through normal namespace
// operations, including quota failure and cancellation, without race timing.
#[test]
fn native_staged_tree_is_private_until_exact_root_publication() {
    use core::{num::NonZeroU64, time::Duration};

    use axfs_ng_vfs::{NativeDirectoryCopy, NativeTreeSpec};

    let root = Mountpoint::new_root(&axfs_backends::memory::tmpfs_with_limits(
        None,
        NonZeroU64::new(4),
    ))
    .root_location();
    let before = root.entry().filesystem().stat().unwrap().free_file_count;
    let nlink = root.metadata().unwrap().nlink;
    let lease = root
        .observe_native_missing("tree")
        .unwrap()
        .unwrap()
        .reserve()
        .unwrap();
    let spec = |names: &[&str]| NativeTreeSpec {
        directories: names
            .iter()
            .map(|name| NativeDirectoryCopy {
                name: (*name).into(),
                attr: ATTR,
                atime: Duration::from_secs(1),
                mtime: Duration::from_secs(2),
                xattrs: Vec::new(),
            })
            .collect(),
        leaf_name: "file".into(),
        leaf_attr: ATTR,
    };
    // The failure occurs after several private directory inodes exist.
    assert!(matches!(
        lease.prepare_tree(spec(&["tree", "a", "b"])),
        Err(TerminalSlotError::Rejected(VfsError::StorageFull))
    ));
    assert_eq!(
        root.entry().filesystem().stat().unwrap().free_file_count,
        before
    );
    assert!(matches!(
        root.lookup_no_follow("tree"),
        Err(VfsError::NotFound)
    ));
    {
        let prepared = lease.prepare_tree(spec(&["tree", "a"])).unwrap();
        assert!(matches!(
            root.lookup_no_follow("tree"),
            Err(VfsError::NotFound)
        ));
        assert_eq!(root.metadata().unwrap().nlink, nlink);
        assert_eq!(
            root.mountpoint().set_readonly(true),
            Err(VfsError::ResourceBusy)
        );
        drop(prepared);
    }
    assert_eq!(
        root.entry().filesystem().stat().unwrap().free_file_count,
        before
    );
    root.create("other", CreateSpec::Regular, ATTR).unwrap();
    root.unlink("other", false).unwrap();
    let installed = lease
        .prepare_tree(spec(&["tree", "a"]))
        .unwrap()
        .publish()
        .unwrap();
    installed.status.unwrap();
    assert!(
        root.lookup_no_follow("tree")
            .unwrap()
            .ptr_eq(&installed.root)
    );
    assert!(
        installed
            .root
            .lookup_no_follow("a")
            .unwrap()
            .ptr_eq(&installed.directories[1])
    );
    assert!(
        installed.directories[1]
            .lookup_no_follow("file")
            .unwrap()
            .ptr_eq(&installed.leaf)
    );
    assert_eq!(root.metadata().unwrap().nlink, nlink + 1);
    assert_eq!(
        installed.root.rename("a", &installed.root, "moved"),
        Err(VfsError::ResourceBusy)
    );
    drop((installed, lease));
    root.rename("tree", &root, "published").unwrap();
}
