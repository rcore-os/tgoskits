use alloc::{string::String, sync::Arc};
use core::{any::Any, ops::ControlFlow};
use std::sync::Mutex;

#[cfg(feature = "vfs")]
use axfs_ng_vfs::tree::{DirSchema, SimpleDir, SimpleSymlink};
use axfs_ng_vfs::{
    AccessPolicy, CreateAttr, CreateSpec, DirEntry, DirEntrySink, DirMutOps, DirNode, DirNodeOps,
    DirectoryCursor, FileNode, Filesystem, FilesystemOps, InstalledEntry, Location, Metadata,
    MetadataUpdate, MountNamespace, Mountpoint, NodeOps, NodePermission, NodeType, Reference,
    RenameOptions, TerminalSlotError, VfsError, VfsResult, WeakDirEntry,
    path::{Path, ValidatedName},
    tree::{SimpleFile, SimpleFs, SimpleFsNode},
};

use super::{FsContext, OpenOptions, ResolveFlags, WalkTarget, credentials};
use crate::fs_core::{
    LinkResolver,
    walk::{DirectFromSnapshot, FollowTarget},
};

fn regular_create() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true).create(true).direct(true);
    options.no_follow = true;
    options.mode = 0o600;
    options.user = Some((1000, 1000));
    options
}

fn namespace(fs: &FsContext) -> Arc<MountNamespace> {
    #[cfg(feature = "vfs")]
    {
        fs.mount_namespace().clone()
    }
    #[cfg(not(feature = "vfs"))]
    {
        MountNamespace::from_location(fs.root_dir())
    }
}

fn prepare<'ctx>(
    fs: &'ctx FsContext,
    options: &OpenOptions,
    path: &'ctx str,
    policy: &dyn AccessPolicy,
) -> WalkTarget<'ctx> {
    match options
        .prepare_open(
            fs,
            Path::new(path),
            policy,
            ResolveFlags::empty(),
            fs.link_resolver().as_mut(),
        )
        .unwrap()
    {
        ControlFlow::Continue(target) => target,
        ControlFlow::Break(never) => match never {},
    }
}

#[test]
fn prepared_terminal_slot_creates_and_opens_only_the_observed_binding() {
    let root = Mountpoint::new_root(&crate::test_memory::tmpfs()).root_location();
    let parent = root
        .create(
            "dir",
            CreateSpec::Directory,
            CreateAttr::new(NodePermission::from_bits_truncate(0o755), 1000, 1000),
        )
        .unwrap();
    let fs = FsContext::new(root).unwrap();
    let ns = namespace(&fs);
    let options = regular_create();
    let owner = credentials(1000, 1000, &[]);
    let reader = credentials(2000, 2000, &[]);
    let path = "dir/slot";

    let denied = prepare(&fs, &options, path, &reader);
    assert_eq!(
        options.admit_prepared_terminal(&ns, &denied, &reader).err(),
        Some(TerminalSlotError::Rejected(VfsError::PermissionDenied))
    );
    let missing = prepare(&fs, &options, path, &owner);
    parent.mountpoint().set_readonly(true).unwrap();
    assert_eq!(
        options.admit_prepared_terminal(&ns, &missing, &owner).err(),
        Some(TerminalSlotError::Rejected(VfsError::ReadOnlyFilesystem))
    );
    assert!(matches!(fs.resolve(path), Err(VfsError::NotFound)));
    parent.mountpoint().set_readonly(false).unwrap();
    let admitted = options
        .admit_prepared_terminal(&ns, &missing, &owner)
        .unwrap()
        .unwrap();
    let (opened, newly_created) = admitted.open().unwrap();
    assert!(newly_created);
    let opened = opened.into_file().unwrap();
    let created = opened.location().clone();
    let attr = created.metadata().unwrap();
    assert_eq!((attr.uid, attr.gid, attr.mode.bits()), (1000, 1000, 0o600));
    assert!(opened.location().ptr_eq(&fs.resolve(path).unwrap()));
    assert_eq!(
        options.admit_prepared_terminal(&ns, &missing, &owner).err(),
        Some(TerminalSlotError::Reobserve)
    );

    let mut exclusive = options.clone();
    exclusive.create_new(true);
    for (readonly, expected) in [
        (true, VfsError::ReadOnlyFilesystem),
        (false, VfsError::AlreadyExists),
    ] {
        parent.mountpoint().set_readonly(readonly).unwrap();
        assert!(matches!(
            exclusive.open_with_credentials(&fs, path, &owner),
            Err(error) if error == expected
        ));
    }

    for (link, target) in [("relative", path), ("absolute", "/dir/slot")] {
        fs.root_dir()
            .create(
                link,
                CreateSpec::Symlink { target },
                CreateAttr::new(attr.mode, attr.uid, attr.gid),
            )
            .unwrap();
    }
    let mut follow = options.clone();
    follow.no_follow = false;
    let targets = ["relative", "absolute"].map(|path| prepare(&fs, &follow, path, &owner));
    let admitted = targets.each_ref().map(|target| {
        follow
            .admit_prepared_terminal(&ns, target, &owner)
            .unwrap()
            .unwrap()
    });
    parent.rename("slot", &parent, "moved").unwrap();
    let replacement = parent
        .create(
            "slot",
            CreateSpec::Regular,
            CreateAttr::new(attr.mode, attr.uid, attr.gid),
        )
        .unwrap();
    let moved = parent.lookup_no_follow("moved").unwrap();
    for (admitted, target) in admitted.into_iter().zip(&targets) {
        assert_eq!(
            follow.admit_prepared_terminal(&ns, target, &owner).err(),
            Some(TerminalSlotError::Reobserve)
        );
        let (opened, newly_created) = admitted.open().unwrap();
        assert!(!newly_created);
        let opened = opened.into_file().unwrap();
        assert!(opened.location().ptr_eq(&created));
        assert!(opened.location().ptr_eq(&moved));
        assert!(!opened.location().ptr_eq(&replacement));
    }
}

#[test]
fn prepared_terminal_slot_consumes_direct_snapshot_evidence() {
    let root = Mountpoint::new_root(&crate::test_memory::tmpfs()).root_location();
    let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 1000, 1000);
    let cwd = root.create("cwd", CreateSpec::Directory, attr).unwrap();
    cwd.create("hop", CreateSpec::Directory, attr).unwrap();
    cwd.create("symlink", CreateSpec::Symlink { target: "cwd-file" }, attr)
        .unwrap();
    let fs = FsContext::new(root.clone())
        .unwrap()
        .with_current_dir(cwd.clone())
        .unwrap();
    let ns = namespace(&fs);
    let options = regular_create();
    let policy = &axfs_ng_vfs::AllowAllPolicy;

    for (path, parent, from_root) in [("/root-file", &root, true), ("cwd-file", &cwd, false)] {
        let target = prepare(&fs, &options, path, policy);
        let WalkTarget::Missing(terminal) = &target else {
            panic!("expected a missing name at the snapshot start");
        };
        assert!(terminal.parent().ptr_eq(parent));
        match terminal.direct_from_snapshot() {
            Some(DirectFromSnapshot::Root(snapshot)) if from_root => {
                assert!(core::ptr::eq(snapshot, &fs));
            }
            Some(DirectFromSnapshot::Cwd(snapshot)) if !from_root => {
                assert!(core::ptr::eq(snapshot, &fs));
            }
            _ => panic!("wrong snapshot start for {path}"),
        }
        #[cfg(feature = "vfs")]
        assert!(
            options
                .admit_prepared_terminal(&MountNamespace::from_location(&root), &target, policy)
                .unwrap()
                .is_none()
        );

        let (opened, created) = options
            .admit_prepared_terminal(&ns, &target, policy)
            .unwrap()
            .unwrap()
            .open()
            .unwrap();
        assert!(created);
        let opened = opened.into_file().unwrap();
        let existing = prepare(&fs, &options, path, policy);
        assert!(matches!(
            &existing,
            WalkTarget::Existing { observed_name: Some(terminal), .. }
                if terminal.direct_from_snapshot().is_some()
        ));
        let (reopened, created) = options
            .admit_prepared_terminal(&ns, &existing, policy)
            .unwrap()
            .unwrap()
            .open()
            .unwrap();
        assert!(!created);
        assert!(
            opened
                .location()
                .ptr_eq(reopened.into_file().unwrap().location())
        );
        assert!(
            opened
                .location()
                .ptr_eq(&parent.lookup_no_follow(&terminal.name).unwrap())
        );
    }

    let mut follow = options.clone();
    follow.no_follow = false;
    assert!(matches!(
        prepare(&fs, &options, "symlink", policy),
        WalkTarget::Existing { location, observed_name: Some(terminal), .. }
            if location.node_type() == NodeType::Symlink && terminal.direct_from_snapshot().is_none()
    ));
    assert!(matches!(
        options.open_with_credentials(&fs, "symlink", policy),
        Err(VfsError::FilesystemLoop)
    ));
    let fd_context = fs.with_dirfd(cwd.clone()).unwrap();
    for (snapshot, path, parent) in [
        (&fs, "hop/../cwd-file", &cwd),
        (&fs, "../cwd/cwd-file", &cwd),
        (&fs, "symlink", &cwd),
        (&fs, "./cwd-file", &cwd),
        (&fs, "//root-file", &root),
        (&fs, "hop/", &cwd),
        (&fd_context, "cwd-file", &cwd),
    ] {
        assert!(
            matches!(
                prepare(snapshot, &follow, path, policy),
                WalkTarget::Existing { observed_name: Some(terminal), .. }
                    if terminal.parent().ptr_eq(parent)
                        && terminal.direct_from_snapshot().is_none()
            ),
            "{path}"
        );
    }
}

#[test]
fn prepared_terminal_slot_omits_names_not_bound_to_the_visible_target() {
    struct Jump(Location);

    impl LinkResolver for Jump {
        fn is_magic_link(&self, _: &Location) -> bool {
            true
        }

        fn resolve_link(&mut self, _: &Location) -> VfsResult<FollowTarget> {
            Ok(FollowTarget::Jump(self.0.clone()))
        }
    }

    let root = Mountpoint::new_root(&crate::test_memory::tmpfs()).root_location();
    let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 1000, 1000);
    let dir = root.create("dir", CreateSpec::Directory, attr).unwrap();
    let covered = root.create("mount", CreateSpec::Directory, attr).unwrap();
    let mounted = covered
        .mount_with_source(&crate::test_memory::tmpfs(), "terminal-test")
        .unwrap()
        .root_location();
    let file = mounted.create("file", CreateSpec::Regular, attr).unwrap();
    root.create("magic", CreateSpec::Symlink { target: "unused" }, attr)
        .unwrap();
    let fs = FsContext::new(root.clone()).unwrap();
    let owner = credentials(1000, 1000, &[]);
    let mut options = OpenOptions::new();
    options.read(true);
    for (path, expected) in [
        ("/", &root),
        (".", &root),
        ("dir/.", &dir),
        ("dir/..", &root),
        ("mount", &mounted),
    ] {
        assert!(
            matches!(
                prepare(&fs, &options, path, &owner),
                WalkTarget::Existing { location, observed_name: None, .. }
                    if location.ptr_eq(expected)
            ),
            "{path}"
        );
    }
    let crossed = prepare(&fs, &options, "mount", &owner);
    assert!(
        options
            .admit_prepared_terminal(&namespace(&fs), &crossed, &owner)
            .unwrap()
            .is_none()
    );
    // An earlier crossing does not change the source of a later name lookup.
    assert!(matches!(
        prepare(&fs, &options, "mount/file", &owner),
        WalkTarget::Existing {
            location,
            observed_name: Some(terminal),
            ..
        } if location.ptr_eq(&file) && terminal.parent().ptr_eq(&mounted) && terminal.name == "file" && terminal.direct_from_snapshot().is_none()
    ));
    assert!(matches!(
        options.prepare_open(
            &fs,
            Path::new("magic"),
            &owner,
            ResolveFlags::empty(),
            &mut Jump(file.clone()),
        ),
        Ok(ControlFlow::Continue(WalkTarget::Existing {
            location,
            observed_name: None,
            ..
        })) if location.ptr_eq(&file)
    ));
}

#[test]
fn prepared_terminal_slot_reports_committed_error_without_retrying() {
    let filesystem = completion_fault_filesystem(true);
    let root = Mountpoint::new_root(&filesystem).root_location();
    let fs = FsContext::new(root.clone()).unwrap();
    let ns = namespace(&fs);
    let options = regular_create();
    let owner = credentials(1000, 1000, &[]);
    let unsupported = prepare(&fs, &options, "unsupported", &owner);
    assert_eq!(
        options
            .admit_prepared_terminal(&ns, &unsupported, &owner)
            .err(),
        Some(TerminalSlotError::Rejected(VfsError::OperationNotSupported))
    );
    assert!(matches!(fs.resolve("unsupported"), Err(VfsError::NotFound)));
    let missing = prepare(&fs, &options, "slot", &owner);

    assert_eq!(
        options.admit_prepared_terminal(&ns, &missing, &owner).err(),
        Some(TerminalSlotError::Committed(VfsError::Io))
    );
    assert_eq!(
        fs.resolve("slot").unwrap().node_type(),
        NodeType::RegularFile
    );
    let backend = root.entry().downcast::<CompletionFaultDir>().unwrap();
    assert_eq!(backend.state.lock().unwrap().attempts, 2);
    let uncertain = prepare(&fs, &options, "uncertain", &owner);
    assert_eq!(
        options
            .admit_prepared_terminal(&ns, &uncertain, &owner)
            .err(),
        Some(TerminalSlotError::Indeterminate(
            VfsError::OperationNotSupported
        ))
    );
    let result = options.open_with_options_and_status(
        &fs,
        "uncertain",
        &owner,
        ResolveFlags::empty(),
        &mut crate::fs_core::DefaultLinkResolver as &mut dyn crate::fs_core::LinkResolver,
    );
    assert!(matches!(result, Err(VfsError::OperationNotSupported)));
    // Exactly one mutation for each explicit call; no compatibility create.
    assert_eq!(backend.state.lock().unwrap().attempts, 4);
}

#[cfg(feature = "vfs")]
#[test]
fn root_terminal_open_creates_with_the_original_permission_order() {
    let root = Mountpoint::new_root(&crate::test_memory::tmpfs()).root_location();
    let fs = FsContext::new(root.clone()).unwrap();
    let mut options = regular_create();
    options.create_new(true);
    let policy = TerminalOpenPolicy::default();
    let opened = options
        .open_with_credentials(&fs, "/slot", &policy)
        .unwrap()
        .into_file()
        .unwrap();
    assert!(
        opened
            .location()
            .ptr_eq(&root.lookup_no_follow("slot").unwrap())
    );
    // Initial root search and the reserved terminal's independent search.
    assert_eq!(*policy.searches.lock().unwrap(), 2);
    for (readonly, expected) in [
        (false, VfsError::AlreadyExists),
        (true, VfsError::ReadOnlyFilesystem),
    ] {
        root.mountpoint().set_readonly(readonly).unwrap();
        assert!(matches!(
            options.open_with_credentials(&fs, "/slot", &policy),
            Err(error) if error == expected
        ));
    }
}

#[cfg(feature = "vfs")]
#[test]
fn multi_component_terminal_open_admits_only_plain_root_descent() {
    let root = Mountpoint::new_root(&crate::test_memory::tmpfs()).root_location();
    let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 1000, 1000);
    let first = root.create("first", CreateSpec::Directory, attr).unwrap();
    let parent = first.create("second", CreateSpec::Directory, attr).unwrap();
    let fs = FsContext::new(root).unwrap();
    let mut options = regular_create();
    options.create_new(true);

    for (path, name, searches) in [
        ("/first/second/admitted", "admitted", 9),
        ("/first/./second/legacy", "legacy", 6),
    ] {
        let policy = TerminalOpenPolicy::default();
        let opened = options.open_with_credentials(&fs, path, &policy).unwrap();
        assert!(
            opened
                .into_file()
                .unwrap()
                .location()
                .ptr_eq(&parent.lookup_no_follow(name).unwrap())
        );
        // The walk checks one, then two, then three directories. Only
        // admission repeats the terminal search across the reserved chain.
        assert_eq!(*policy.searches.lock().unwrap(), searches, "{path}");
    }
}

#[cfg(feature = "vfs")]
#[test]
fn beneath_terminal_open_admits_plain_descent_from_mount_root_dirfd() {
    let root = Mountpoint::new_root(&crate::test_memory::tmpfs()).root_location();
    let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 1000, 1000);
    let first = root.create("first", CreateSpec::Directory, attr).unwrap();
    let parent = first.create("second", CreateSpec::Directory, attr).unwrap();
    let fs = FsContext::new(root.clone())
        .unwrap()
        .with_dirfd(root)
        .unwrap();
    let mut options = regular_create();
    options.create_new(true);
    let open = |path, flags, policy: &TerminalOpenPolicy| {
        options.open_with_options_and_status(&fs, path, policy, flags, fs.link_resolver().as_mut())
    };

    parent
        .create("walk-only", CreateSpec::Regular, attr)
        .unwrap();
    let mut existing_options = OpenOptions::new();
    existing_options.read(true);
    let walk_policy = TerminalOpenPolicy::default();
    let ControlFlow::Continue((walked, created)) = existing_options
        .open_with_options_and_status(
            &fs,
            "first/./second/walk-only",
            &walk_policy,
            ResolveFlags::BENEATH,
            fs.link_resolver().as_mut(),
        )
        .unwrap()
    else {
        panic!("expected a filesystem open");
    };
    assert!(!created);
    assert!(
        walked
            .into_file()
            .unwrap()
            .location()
            .ptr_eq(&parent.lookup_no_follow("walk-only").unwrap())
    );
    let walk_searches = *walk_policy.searches.lock().unwrap();
    assert_eq!(walk_searches, 6);

    for (path, name, flags) in [
        ("first/second/admitted", "admitted", ResolveFlags::BENEATH),
        (
            "first/second/mixed",
            "mixed",
            ResolveFlags::BENEATH | ResolveFlags::NO_XDEV,
        ),
    ] {
        let policy = TerminalOpenPolicy::tracing();
        let ControlFlow::Continue((opened, created)) = open(path, flags, &policy).unwrap() else {
            panic!("expected a filesystem open");
        };
        assert!(created);
        assert!(
            opened
                .into_file()
                .unwrap()
                .location()
                .ptr_eq(&parent.lookup_no_follow(name).unwrap())
        );
        // Both flag combinations take the same admission path. The walk
        // checks each component's parent up to dirfd; admission checks the
        // reserved terminal parent's ancestry once more, then parent WRITE.
        policy.assert_search_trace(&[
            fs.current_dir(),
            &first,
            fs.current_dir(),
            &parent,
            &first,
            fs.current_dir(),
            &parent,
            &first,
            fs.current_dir(),
        ]);
        policy.assert_create_write(&parent);
    }

    let policy = TerminalOpenPolicy::default();
    let ControlFlow::Continue((opened, created)) =
        open("first/./second/dot", ResolveFlags::BENEATH, &policy).unwrap()
    else {
        panic!("expected a filesystem open");
    };
    assert!(created);
    assert!(
        opened
            .into_file()
            .unwrap()
            .location()
            .ptr_eq(&parent.lookup_no_follow("dot").unwrap())
    );
    // The walk performs the same six search checks as the existing-entry
    // control. Admission then rechecks root/first/second under reserved slots.
    assert_eq!(*policy.searches.lock().unwrap(), walk_searches + 3);

    let policy = TerminalOpenPolicy::default();
    assert!(matches!(
        open("/first/second/absolute", ResolveFlags::BENEATH, &policy),
        Err(VfsError::CrossesDevices)
    ));
    assert!(matches!(
        parent.lookup_no_follow("absolute"),
        Err(VfsError::NotFound)
    ));
}

#[cfg(feature = "vfs")]
#[test]
fn in_root_terminal_open_uses_the_selected_mount_root() {
    let mount_root = Mountpoint::new_root(&crate::test_memory::tmpfs()).root_location();
    let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 1000, 1000);
    let process_root = mount_root
        .create("process", CreateSpec::Directory, attr)
        .unwrap();
    let selected_parent = mount_root
        .create("dir", CreateSpec::Directory, attr)
        .unwrap();
    let process_parent = process_root
        .create("dir", CreateSpec::Directory, attr)
        .unwrap();
    let process = FsContext::new(process_root).unwrap();
    let selected = process.with_dirfd(mount_root).unwrap();
    let mut options = regular_create();
    options.create_new(true);
    let open = |fs: &FsContext, path, flags, policy: &TerminalOpenPolicy| {
        options.open_with_options_and_status(&fs, path, policy, flags, fs.link_resolver().as_mut())
    };

    selected_parent
        .create("walk-only", CreateSpec::Regular, attr)
        .unwrap();
    let mut existing_options = OpenOptions::new();
    existing_options.read(true);
    let walk_policy = TerminalOpenPolicy::default();
    let ControlFlow::Continue((walked, created)) = existing_options
        .open_with_options_and_status(
            &selected,
            "/dir/./walk-only",
            &walk_policy,
            ResolveFlags::IN_ROOT,
            selected.link_resolver().as_mut(),
        )
        .unwrap()
    else {
        panic!("expected a filesystem open");
    };
    assert!(!created);
    assert!(
        walked
            .into_file()
            .unwrap()
            .location()
            .ptr_eq(&selected_parent.lookup_no_follow("walk-only").unwrap())
    );
    let walk_searches = *walk_policy.searches.lock().unwrap();
    assert_eq!(walk_searches, 3);

    for (fs, path, name, expected, other, searches) in [
        (
            &selected,
            "/dir/absolute",
            "absolute",
            &selected_parent,
            &process_parent,
            5,
        ),
        (
            &selected,
            "dir/relative",
            "relative",
            &selected_parent,
            &process_parent,
            5,
        ),
        (
            &process,
            "/dir/non-mount-root",
            "non-mount-root",
            &process_parent,
            &selected_parent,
            5,
        ),
    ] {
        let policy = TerminalOpenPolicy::default();
        let ControlFlow::Continue((opened, created)) =
            open(fs, path, ResolveFlags::IN_ROOT, &policy).unwrap()
        else {
            panic!("expected a filesystem open");
        };
        assert!(created);
        assert!(
            opened
                .into_file()
                .unwrap()
                .location()
                .ptr_eq(&expected.lookup_no_follow(name).unwrap())
        );
        assert!(matches!(
            other.lookup_no_follow(name),
            Err(VfsError::NotFound)
        ));
        // Only admission repeats EXEC on the terminal parent and the held start.
        assert_eq!(*policy.searches.lock().unwrap(), searches, "{path}");
    }

    let policy = TerminalOpenPolicy::default();
    let ControlFlow::Continue((opened, created)) =
        open(&selected, "/dir/./dot", ResolveFlags::IN_ROOT, &policy).unwrap()
    else {
        panic!("expected a filesystem open");
    };
    assert!(created);
    assert!(
        opened
            .into_file()
            .unwrap()
            .location()
            .ptr_eq(&selected_parent.lookup_no_follow("dot").unwrap())
    );
    // The walk performs the same three search checks as the existing-entry
    // control. Admission rechecks the selected parent and mount-root boundary.
    assert_eq!(*policy.searches.lock().unwrap(), walk_searches + 2);

    let policy = TerminalOpenPolicy::default();
    assert!(matches!(
        open(
            &selected,
            "/dir/mixed",
            ResolveFlags::IN_ROOT | ResolveFlags::BENEATH,
            &policy
        ),
        Err(VfsError::InvalidInput)
    ));
    assert!(matches!(
        selected_parent.lookup_no_follow("mixed"),
        Err(VfsError::NotFound)
    ));
}

#[cfg(feature = "vfs")]
#[test]
fn selected_terminal_create_preserves_search_boundary_and_existing_truncate() {
    let root = Mountpoint::new_root(&crate::test_memory::tmpfs()).root_location();
    let mode = NodePermission::from_bits_truncate(0o755);
    let enclosing = root
        .create(
            "enclosing",
            CreateSpec::Directory,
            CreateAttr::new(mode, 0, 0),
        )
        .unwrap();
    let attr = CreateAttr::new(mode, 1000, 1000);
    let start = enclosing
        .create("start", CreateSpec::Directory, attr)
        .unwrap();
    let branch = start.create("branch", CreateSpec::Directory, attr).unwrap();
    let fs = FsContext::new(root).unwrap();
    let cwd = fs.with_current_dir(start.clone()).unwrap();
    let dirfd = fs.with_dirfd(start.clone()).unwrap();
    let mut options = regular_create();
    options.write(true).create_new(true);
    let open = |options: &OpenOptions, fs: &FsContext, path, flags, policy: &dyn AccessPolicy| {
        options.open_with_options_and_status(fs, path, policy, flags, fs.link_resolver().as_mut())
    };

    for (fs, parent, path, name, flags, searches) in [
        (&dirfd, &start, "direct", "direct", ResolveFlags::BENEATH, 2),
        (
            &dirfd,
            &branch,
            "/branch/absolute",
            "absolute",
            ResolveFlags::IN_ROOT,
            5,
        ),
        (
            &cwd,
            &branch,
            "branch/relative",
            "relative",
            ResolveFlags::empty(),
            11,
        ),
        (
            &cwd,
            &branch,
            "branch/./dot",
            "dot",
            ResolveFlags::empty(),
            7,
        ),
    ] {
        let policy = TerminalOpenPolicy::default();
        let ControlFlow::Continue((opened, created)) =
            open(&options, fs, path, flags, &policy).unwrap()
        else {
            panic!("expected a filesystem open");
        };
        assert!(created);
        assert!(
            opened
                .into_file()
                .unwrap()
                .location()
                .ptr_eq(&parent.lookup_no_follow(name).unwrap())
        );
        // Only admitted creates repeat EXEC; the unqualified cwd also
        // searches its enclosing directory and the process root.
        assert_eq!(*policy.searches.lock().unwrap(), searches, "{path}");
    }

    let original = branch.lookup_no_follow("absolute").unwrap();
    options.create_new(false);
    let file = options
        .open_loc(original.clone())
        .unwrap()
        .into_file()
        .unwrap();
    file.set_len(32).unwrap();
    assert_eq!(original.metadata().unwrap().size, 32);
    let mut truncate = options.clone();
    truncate.create(false).truncate(true);
    let policy = TerminalOpenPolicy::default();
    let ControlFlow::Continue((opened, created)) = open(
        &truncate,
        &dirfd,
        "/branch/absolute",
        ResolveFlags::IN_ROOT | ResolveFlags::NO_XDEV,
        &policy,
    )
    .unwrap() else {
        panic!("expected an existing file");
    };
    assert!(!created);
    assert!(opened.into_file().unwrap().location().ptr_eq(&original));
    assert_eq!(original.metadata().unwrap().size, 0);
    // The three walk searches plus the two reserved-chain searches.
    assert_eq!(*policy.searches.lock().unwrap(), 5);

    enclosing
        .update_metadata(MetadataUpdate {
            mode: Some(NodePermission::from_bits_truncate(0o700)),
            ..Default::default()
        })
        .unwrap();
    assert!(matches!(
        open(
            &options,
            &cwd,
            "branch/denied",
            ResolveFlags::BENEATH,
            &credentials(1000, 1000, &[])
        ),
        Err(VfsError::PermissionDenied)
    ));
    assert!(matches!(
        branch.lookup_no_follow("denied"),
        Err(VfsError::NotFound)
    ));
}

#[cfg(feature = "vfs")]
#[test]
fn scoped_create_admits_relative_links_and_recorded_parent_steps() {
    let root = Mountpoint::new_root(&crate::test_memory::tmpfs()).root_location();
    let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 1000, 1000);
    let start = root.create("start", CreateSpec::Directory, attr).unwrap();
    let first = start.create("first", CreateSpec::Directory, attr).unwrap();
    let second = first.create("second", CreateSpec::Directory, attr).unwrap();
    first.create("side", CreateSpec::Directory, attr).unwrap();
    start
        .create(
            "entry",
            CreateSpec::Symlink {
                target: "first/alias",
            },
            attr,
        )
        .unwrap();
    first
        .create(
            "alias",
            CreateSpec::Symlink {
                target: "side/../second",
            },
            attr,
        )
        .unwrap();
    second
        .create("last", CreateSpec::Symlink { target: "absent" }, attr)
        .unwrap();

    let fs = FsContext::new(root).unwrap().with_dirfd(start).unwrap();
    let mut options = regular_create();
    options.no_follow = false;
    let open = |options: &OpenOptions, path, flags, policy: &dyn AccessPolicy| {
        options.open_with_options_and_status(&fs, path, policy, flags, fs.link_resolver().as_mut())
    };

    for (path, name, flags, searches) in [
        ("entry/file", "file", ResolveFlags::BENEATH, 28),
        (
            "first/side/../second/parent",
            "parent",
            ResolveFlags::IN_ROOT,
            22,
        ),
    ] {
        let policy = TerminalOpenPolicy::default();
        let ControlFlow::Continue((opened, created)) =
            open(&options, path, flags, &policy).unwrap()
        else {
            panic!("expected a filesystem open");
        };
        assert!(created);
        assert!(
            opened
                .into_file()
                .unwrap()
                .location()
                .ptr_eq(&second.lookup_no_follow(name).unwrap())
        );
        // Admission repeats the actual searches, including the directory
        // left by '..', not just the terminal parent's current ancestry.
        assert_eq!(*policy.searches.lock().unwrap(), searches, "{path}");
    }

    let policy = TerminalOpenPolicy::default();
    options.create_new(true);
    assert!(matches!(
        open(&options, "entry/last", ResolveFlags::BENEATH, &policy),
        Err(VfsError::AlreadyExists)
    ));
    options.create_new(false);
    options.no_follow = true;
    assert!(matches!(
        open(&options, "entry/last", ResolveFlags::BENEATH, &policy),
        Err(VfsError::FilesystemLoop)
    ));
    assert!(matches!(
        second.lookup_no_follow("absent"),
        Err(VfsError::NotFound)
    ));
}

#[cfg(feature = "vfs")]
#[test]
fn scoped_create_follows_the_original_terminal_link() {
    let root = Mountpoint::new_root(&crate::test_memory::tmpfs()).root_location();
    let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 1000, 1000);
    let start = root.create("start", CreateSpec::Directory, attr).unwrap();
    let dir = start.create("dir", CreateSpec::Directory, attr).unwrap();
    let existing = dir.create("existing", CreateSpec::Regular, attr).unwrap();
    start
        .create(
            "present",
            CreateSpec::Symlink {
                target: "dir/existing",
            },
            attr,
        )
        .unwrap();
    start
        .create("dangling", CreateSpec::Symlink { target: "dir/new" }, attr)
        .unwrap();
    let fs = FsContext::new(root).unwrap().with_dirfd(start).unwrap();
    let open = |options: &OpenOptions, path, flags, policy: &dyn AccessPolicy| {
        options.open_with_options_and_status(&fs, path, policy, flags, fs.link_resolver().as_mut())
    };

    let mut options = regular_create();
    options.no_follow = false;
    let policy = TerminalOpenPolicy::default();
    let ControlFlow::Continue((opened, created)) =
        open(&options, "present", ResolveFlags::BENEATH, &policy).unwrap()
    else {
        panic!("expected the link target");
    };
    assert!(!created);
    assert!(opened.into_file().unwrap().location().ptr_eq(&existing));
    assert_eq!(*policy.searches.lock().unwrap(), 4);

    let policy = TerminalOpenPolicy::default();
    options.create_new(true);
    assert!(matches!(
        open(&options, "dangling", ResolveFlags::BENEATH, &policy),
        Err(VfsError::AlreadyExists)
    ));
    options.create_new(false);
    options.no_follow = true;
    assert!(matches!(
        open(&options, "dangling", ResolveFlags::BENEATH, &policy),
        Err(VfsError::FilesystemLoop)
    ));
    options.no_follow = false;
    assert!(matches!(
        open(&options, "present/", ResolveFlags::IN_ROOT, &policy),
        Err(VfsError::NotADirectory)
    ));
    options.create(false);
    assert!(matches!(
        open(&options, "dangling", ResolveFlags::IN_ROOT, &policy),
        Err(VfsError::NotFound)
    ));
    assert!(matches!(
        dir.lookup_no_follow("new"),
        Err(VfsError::NotFound)
    ));

    options.create(true);
    let policy = TerminalOpenPolicy::default();
    let ControlFlow::Continue((opened, created)) =
        open(&options, "dangling", ResolveFlags::IN_ROOT, &policy).unwrap()
    else {
        panic!("expected a newly created link target");
    };
    assert!(created);
    assert!(
        opened
            .into_file()
            .unwrap()
            .location()
            .ptr_eq(&dir.lookup_no_follow("new").unwrap())
    );
    // The original terminal link and the search of its expansion precede
    // the same search replay under the VFS reservations.
    assert_eq!(*policy.searches.lock().unwrap(), 8);
}

#[cfg(feature = "vfs")]
#[test]
fn scoped_create_admits_mount_crossing_and_return() {
    let root = Mountpoint::new_root(&crate::test_memory::tmpfs()).root_location();
    let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 1000, 1000);
    let mount_at = root.create("mounted", CreateSpec::Directory, attr).unwrap();
    let mounted = mount_at
        .mount(&crate::test_memory::tmpfs())
        .unwrap()
        .root_location();
    // One component follows the named cover and a real root stack.
    let mounted = mounted
        .mount(&crate::test_memory::tmpfs())
        .unwrap()
        .root_location();
    let dir = mounted.create("dir", CreateSpec::Directory, attr).unwrap();
    let landing = root.create("landing", CreateSpec::Directory, attr).unwrap();
    mounted
        .create(
            "return",
            CreateSpec::Symlink {
                target: "/../landing",
            },
            attr,
        )
        .unwrap();
    let fs = FsContext::new(root.clone())
        .unwrap()
        .with_dirfd(root.clone())
        .unwrap();
    let options = regular_create();

    let policy = TerminalOpenPolicy::default();
    let ControlFlow::Continue((opened, created)) = options
        .open_with_options_and_status(
            &fs,
            "mounted/dir/file",
            &policy,
            ResolveFlags::BENEATH,
            fs.link_resolver().as_mut(),
        )
        .unwrap()
    else {
        panic!("expected a filesystem open on the selected mount");
    };
    let file = opened.into_file().unwrap();
    assert!(
        created
            && file
                .location()
                .ptr_eq(&dir.lookup_no_follow("file").unwrap())
    );
    // The same three directory searches (with their original cutoffs)
    // run during the walk and again under admission.
    assert_eq!(*policy.searches.lock().unwrap(), 12);

    for (snapshot, path, flags, parent, name, searches) in [
        (
            fs.clone(),
            "mounted/../landing/up",
            ResolveFlags::BENEATH,
            &landing,
            "up",
            12,
        ),
        (
            fs.clone(),
            "mounted/return/reset",
            ResolveFlags::IN_ROOT,
            &landing,
            "reset",
            14,
        ),
        (
            fs.with_dirfd(mounted.clone()).unwrap(),
            "/../dir/pinned",
            ResolveFlags::IN_ROOT | ResolveFlags::NO_XDEV,
            &dir,
            "pinned",
            8,
        ),
    ] {
        let policy = TerminalOpenPolicy::default();
        let ControlFlow::Continue((opened, created)) = options
            .open_with_options_and_status(
                &snapshot,
                path,
                &policy,
                flags,
                snapshot.link_resolver().as_mut(),
            )
            .unwrap()
        else {
            panic!("expected a file at the observed destination");
        };
        assert!(created);
        assert!(
            opened
                .into_file()
                .unwrap()
                .location()
                .ptr_eq(&parent.lookup_no_follow(name).unwrap())
        );
        assert_eq!(*policy.searches.lock().unwrap(), searches, "{path}");
    }

    assert!(matches!(
        options.open_with_options_and_status(
            &fs,
            "mounted/dir/no-cross",
            &policy,
            ResolveFlags::BENEATH | ResolveFlags::NO_XDEV,
            fs.link_resolver().as_mut(),
        ),
        Err(VfsError::CrossesDevices)
    ));
    assert!(matches!(
        dir.lookup_no_follow("no-cross"),
        Err(VfsError::NotFound)
    ));

    // This ordinary request starts at a held mount root with no preceding
    // descent. NO_MAGICLINKS keeps the normal parent operation and DAC walk;
    // it does not request the scoped admission exercised above.
    let cwd = fs.with_current_dir(mounted).unwrap();
    let policy = TerminalOpenPolicy::tracing();
    let ControlFlow::Continue((opened, created)) = options
        .open_with_options_and_status(
            &cwd,
            "../landing/from-cwd",
            &policy,
            ResolveFlags::NO_MAGICLINKS,
            cwd.link_resolver().as_mut(),
        )
        .unwrap()
    else {
        panic!("expected ordinary creation after the actual parent operation");
    };
    assert!(created);
    assert!(
        opened
            .into_file()
            .unwrap()
            .location()
            .ptr_eq(&landing.lookup_no_follow("from-cwd").unwrap())
    );
    // NO_MAGICLINKS alone is not BENEATH/IN_ROOT scoped admission.
    // Ordinary walk checks ".." from the mounted root to process root,
    // then root for "landing", then landing/root for the terminal name.
    // Its create checks WRITE without inventing an admission replay.
    policy.assert_search_trace(&[cwd.current_dir(), &root, &root, &landing, &root]);
    policy.assert_create_write(&landing);
}

#[cfg(feature = "vfs")]
#[test]
fn covered_snapshot_open_keeps_the_original_cwd_and_dirfd() {
    // A named held directory and a held mount root both keep their backing
    // location while the occupied cover consists of multiple physical edges.
    for mount_root in [false, true] {
        let root = Mountpoint::new_root(&crate::test_memory::tmpfs()).root_location();
        let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 1000, 1000);
        let start = root.create("start", CreateSpec::Directory, attr).unwrap();
        let start = if mount_root {
            start
                .mount(&crate::test_memory::tmpfs())
                .unwrap()
                .root_location()
        } else {
            start
        };
        let inner = start.create("inner", CreateSpec::Directory, attr).unwrap();
        let mount_at = start
            .create("mounted", CreateSpec::Directory, attr)
            .unwrap();
        mount_at.mount(&crate::test_memory::tmpfs()).unwrap();
        start
            .create("link", CreateSpec::Symlink { target: "//inner/" }, attr)
            .unwrap();
        let lower = start.create("file", CreateSpec::Regular, attr).unwrap();
        let fs = FsContext::new(root.clone()).unwrap();
        let cwd = fs.with_current_dir(start.clone()).unwrap();
        let dirfd = fs.with_dirfd(start.clone()).unwrap();
        let cover = start
            .mount(&crate::test_memory::tmpfs())
            .unwrap()
            .root_location();
        let cover = cover
            .mount(&crate::test_memory::tmpfs())
            .unwrap()
            .root_location();
        let upper = cover.create("file", CreateSpec::Regular, attr).unwrap();
        assert!(root.lookup_no_follow("start").unwrap().ptr_eq(&cover));

        let open =
            |options: &OpenOptions, fs: &FsContext, path, flags, policy: &dyn AccessPolicy| {
                options.open_with_options_and_status(
                    fs,
                    path,
                    policy,
                    flags,
                    fs.link_resolver().as_mut(),
                )
            };
        let mut options = regular_create();
        options.create(false);
        let policy = TerminalOpenPolicy::default();
        let ControlFlow::Continue((opened, created)) =
            open(&options, &dirfd, "file", ResolveFlags::BENEATH, &policy).unwrap()
        else {
            panic!("expected the original backing file");
        };
        let file = opened.into_file().unwrap();
        assert!(!created && file.location().ptr_eq(&lower) && !file.location().ptr_eq(&upper));
        assert_eq!(*policy.searches.lock().unwrap(), 2);

        options.create(true);
        for (fs, path, parent, name, flags, searches) in [
            (
                &cwd,
                "cwd-new",
                &start,
                "cwd-new",
                ResolveFlags::empty(),
                // A covered unscoped submount cwd keeps its original
                // checked-open route; the scoped cases replay admission.
                if mount_root { 2 } else { 4 },
            ),
            (
                &dirfd,
                "./inner/fd-new",
                &inner,
                "fd-new",
                ResolveFlags::IN_ROOT | ResolveFlags::NO_XDEV,
                5,
            ),
            (
                &dirfd,
                "mounted/../link/mixed",
                &inner,
                "mixed",
                ResolveFlags::IN_ROOT,
                14,
            ),
        ] {
            let policy = TerminalOpenPolicy::default();
            let ControlFlow::Continue((opened, created)) =
                open(&options, fs, path, flags, &policy).unwrap()
            else {
                panic!("expected creation on the original backing mount");
            };
            assert!(created);
            assert!(
                opened
                    .into_file()
                    .unwrap()
                    .location()
                    .ptr_eq(&parent.lookup_no_follow(name).unwrap())
            );
            assert_eq!(*policy.searches.lock().unwrap(), searches, "{path}");
        }
        assert!(matches!(
            cover.lookup_no_follow("cwd-new"),
            Err(VfsError::NotFound)
        ));
        assert!(matches!(
            cover.lookup_no_follow("inner"),
            Err(VfsError::NotFound)
        ));
    }
}

#[cfg(feature = "vfs")]
#[test]
fn scoped_create_preserves_link_segment_directory_requirements() {
    let root = Mountpoint::new_root(&crate::test_memory::tmpfs()).root_location();
    let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 1000, 1000);
    let dir = root.create("dir", CreateSpec::Directory, attr).unwrap();
    root.create("plain", CreateSpec::Regular, attr).unwrap();
    for (name, target) in [
        ("next", "dir"),
        ("slash", "next/"),
        ("dot", "next/."),
        ("not-dir", "plain/"),
    ] {
        root.create(name, CreateSpec::Symlink { target }, attr)
            .unwrap();
    }
    let fs = FsContext::new(root.clone())
        .unwrap()
        .with_dirfd(root.clone())
        .unwrap();
    let options = regular_create();
    let open = |path, policy: &TerminalOpenPolicy| {
        options.open_with_options_and_status(
            &fs,
            path,
            policy,
            ResolveFlags::BENEATH,
            fs.link_resolver().as_mut(),
        )
    };
    for (path, name, searches) in [("slash/a", "a", 10), ("dot/b", "b", 14)] {
        let policy = TerminalOpenPolicy::default();
        let ControlFlow::Continue((opened, true)) = open(path, &policy).unwrap() else {
            panic!("expected creation through a link to the selected directory");
        };
        assert!(
            opened
                .into_file()
                .unwrap()
                .location()
                .ptr_eq(&dir.lookup_no_follow(name).unwrap())
        );
        // Search due to the final dot, unlike the slash's type check, runs
        // both at the end of the link expansion and under reservations.
        assert_eq!(*policy.searches.lock().unwrap(), searches, "{path}");
    }
    assert!(matches!(
        open("not-dir/file", &TerminalOpenPolicy::default()),
        Err(VfsError::NotADirectory)
    ));
}

#[cfg(feature = "vfs")]
#[test]
fn in_root_create_replays_the_absolute_link_and_root_clamp() {
    let root = Mountpoint::new_root(&crate::test_memory::tmpfs()).root_location();
    let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 1000, 1000);
    let logical_root = root.create("logical", CreateSpec::Directory, attr).unwrap();
    let process_destination = root.create("dest", CreateSpec::Directory, attr).unwrap();
    let source = logical_root
        .create("source", CreateSpec::Directory, attr)
        .unwrap();
    let destination = logical_root
        .create("dest", CreateSpec::Directory, attr)
        .unwrap();
    source
        .create("hop", CreateSpec::Symlink { target: "/../dest" }, attr)
        .unwrap();
    let fs = FsContext::new(root)
        .unwrap()
        .with_dirfd(logical_root)
        .unwrap();
    let options = regular_create();
    let open = |path, flags, policy: &TerminalOpenPolicy| {
        options.open_with_options_and_status(&fs, path, policy, flags, fs.link_resolver().as_mut())
    };

    for (path, name, flags) in [
        ("source/hop/file", "file", ResolveFlags::IN_ROOT),
        (
            "source/../../dest/clamped",
            "clamped",
            ResolveFlags::IN_ROOT,
        ),
        (
            "./source/hop/dotted",
            "dotted",
            ResolveFlags::IN_ROOT | ResolveFlags::NO_XDEV,
        ),
        (
            "/./source/hop/absolute",
            "absolute",
            ResolveFlags::IN_ROOT | ResolveFlags::NO_MAGICLINKS,
        ),
    ] {
        let policy = TerminalOpenPolicy::default();
        let ControlFlow::Continue((opened, created)) = open(path, flags, &policy).unwrap() else {
            panic!("expected a new file inside the selected logical root");
        };
        assert!(created);
        assert!(
            opened
                .into_file()
                .unwrap()
                .location()
                .ptr_eq(&destination.lookup_no_follow(name).unwrap())
        );
        assert!(matches!(
            process_destination.lookup_no_follow(name),
            Err(VfsError::NotFound)
        ));
        // The search in source still participates after returning to logical_root.
        assert_eq!(*policy.searches.lock().unwrap(), 14, "{path}");
    }

    assert!(matches!(
        open(
            "source/hop/beneath",
            ResolveFlags::BENEATH,
            &TerminalOpenPolicy::default()
        ),
        Err(VfsError::CrossesDevices)
    ));
    assert!(matches!(
        destination.lookup_no_follow("beneath"),
        Err(VfsError::NotFound)
    ));
}

#[cfg(feature = "vfs")]
#[test]
fn beneath_terminal_open_retains_final_link_check_after_unsupported() {
    for selected_start in [false, true] {
        let filesystem = completion_fault_filesystem(true);
        let root = Mountpoint::new_root(&filesystem).root_location();
        let backend = root.entry().downcast::<CompletionFaultDir>().unwrap();
        let branch = DirEntry::new_dir(
            |this| {
                DirNode::new(CompletionFaultDir::new(
                    backend.fs.clone(),
                    this,
                    backend.gate.clone(),
                ))
            },
            Reference::new(Some(root.entry().clone()), String::from("branch")),
        );
        let child = branch.downcast::<CompletionFaultDir>().unwrap();
        child.state.lock().unwrap().uncacheable_late_link = true;
        backend.state.lock().unwrap().branch = Some(branch.downgrade());

        let visible_branch = root.lookup_no_follow("branch").unwrap();
        let fs = FsContext::new(root).unwrap();
        let (fs, path, flags, searches) = if selected_start {
            (
                fs.with_dirfd(visible_branch).unwrap(),
                "/late-link",
                ResolveFlags::IN_ROOT,
                1,
            )
        } else {
            (fs, "branch/late-link", ResolveFlags::BENEATH, 3)
        };
        let policy = TerminalOpenPolicy::default();
        assert!(matches!(
            regular_create().open_with_options_and_status(
                &fs,
                path,
                &policy,
                flags,
                fs.link_resolver().as_mut(),
            ),
            Err(VfsError::FilesystemLoop)
        ));
        // Initial parent searches only: no admission policy or second path walk.
        assert_eq!(*policy.searches.lock().unwrap(), searches);
        let state = child.state.lock().unwrap();
        // Pure lookup, unsupported slot reservation, then read-only reobservation.
        assert_eq!(state.late_link_cache_checks, 3);
        assert_eq!(state.attempts, 0);
    }
}

#[cfg(feature = "vfs")]
#[test]
fn scoped_missing_slot_requires_backend_admission() {
    let filesystem = completion_fault_filesystem(false);
    let root = Mountpoint::new_root(&filesystem).root_location();
    let backend = root.entry().downcast::<CompletionFaultDir>().unwrap();
    let fs = FsContext::new(root.clone())
        .unwrap()
        .with_dirfd(root.clone())
        .unwrap();
    assert!(matches!(
        regular_create().open_with_options_and_status(
            &fs,
            "slot",
            &axfs_ng_vfs::AllowAllPolicy,
            ResolveFlags::BENEATH,
            fs.link_resolver().as_mut(),
        ),
        Err(VfsError::OperationNotSupported)
    ));
    assert_eq!(backend.state.lock().unwrap().attempts, 0);
    assert!(matches!(
        root.lookup_no_follow("slot"),
        Err(VfsError::NotFound)
    ));
}

#[cfg(feature = "vfs")]
#[test]
fn terminal_walk_uses_non_certified_visible_components_once() {
    let options = regular_create();
    for kind in [
        NodeType::RegularFile,
        NodeType::Symlink,
        NodeType::Directory,
    ] {
        let filesystem = completion_fault_filesystem(true);
        let root = Mountpoint::new_root(&filesystem).root_location();
        let backend = root.entry().downcast::<CompletionFaultDir>().unwrap();
        let reference = Reference::new(Some(root.entry().clone()), String::from("branch"));
        let branch = match kind {
            NodeType::RegularFile => DirEntry::new_file(
                FileNode::new(SimpleFile::new_regular(backend.fs.clone(), || Ok(""))),
                reference,
            ),
            NodeType::Symlink => DirEntry::new_symlink(
                SimpleSymlink::new(backend.fs.clone(), || Ok(".")),
                reference,
            ),
            NodeType::Directory => {
                let make = SimpleDir::new_maker(backend.fs.clone(), Arc::new(DirSchema::new()));
                DirEntry::new_dir(|this| DirNode::new(make(this)), reference)
            }
            _ => unreachable!(),
        };
        backend.state.lock().unwrap().branch = Some(branch.downgrade());
        let visible_parent = if kind == NodeType::Directory {
            root.lookup_no_follow("branch")
                .unwrap()
                .mount_with_source(&crate::test_memory::tmpfs(), "test")
                .unwrap()
                .root_location()
        } else {
            root.clone()
        };
        let fs = FsContext::new(root).unwrap();
        backend.state.lock().unwrap().branch_lookups = 0;
        let result = options.prepare_open(
            &fs,
            Path::new("/branch/missing"),
            &axfs_ng_vfs::AllowAllPolicy,
            ResolveFlags::empty(),
            fs.link_resolver().as_mut(),
        );
        if kind == NodeType::RegularFile {
            assert!(matches!(result, Err(VfsError::NotADirectory)));
        } else {
            assert!(matches!(
                result,
                Ok(ControlFlow::Continue(WalkTarget::Missing(terminal)))
                    if terminal.parent().ptr_eq(&visible_parent)
                        && terminal.root_ancestry().is_none()
            ));
        }
        assert_eq!(backend.state.lock().unwrap().branch_lookups, 1, "{kind:?}");
    }
}

#[cfg(feature = "vfs")]
#[test]
fn root_terminal_open_path_only_create_keeps_legacy_behavior() {
    let root = Mountpoint::new_root(&crate::test_memory::tmpfs()).root_location();
    let fs = FsContext::new(root).unwrap();
    let mut options = OpenOptions::new();
    options.read(true).path(true).create(true).no_follow(true);
    let policy = TerminalOpenPolicy::default();

    let opened = options
        .open_with_credentials(&fs, "/slot", &policy)
        .unwrap()
        .into_file()
        .unwrap();
    assert!(opened.location().ptr_eq(&fs.resolve("/slot").unwrap()));
    assert!(opened.flags().contains(super::FileFlags::PATH));
    // Legacy checked-open checks WRITE but does not repeat the walk's EXEC check.
    assert_eq!(*policy.searches.lock().unwrap(), 1);
}

#[cfg(feature = "vfs")]
#[test]
fn root_terminal_open_reobserved_link_only_returns_lookup_errors() {
    for (readonly, exclusive, expected) in [
        (false, false, VfsError::FilesystemLoop),
        (false, true, VfsError::AlreadyExists),
        (true, true, VfsError::ReadOnlyFilesystem),
    ] {
        let filesystem = completion_fault_filesystem(true);
        let root = Mountpoint::new_root(&filesystem).root_location();
        root.mountpoint().set_readonly(readonly).unwrap();
        let backend = root.entry().downcast::<CompletionFaultDir>().unwrap();
        let fs = FsContext::new(root).unwrap();
        let mut options = regular_create();
        options.create_new(exclusive).truncate(true);
        let policy = TerminalOpenPolicy::default();

        assert!(matches!(
            options.open_with_credentials(&fs, "/late-link", &policy),
            Err(actual) if actual == expected
        ));
        // The name was absent at first observation; the second walk found a
        // link without direct evidence. No terminal authorization or create ran.
        assert_eq!(*policy.searches.lock().unwrap(), 2);
        assert_eq!(backend.state.lock().unwrap().attempts, 0);
        assert_eq!(
            fs.root_dir()
                .lookup_no_follow("late-link")
                .unwrap()
                .node_type(),
            NodeType::Symlink
        );
    }
}

#[cfg(feature = "vfs")]
#[test]
fn root_terminal_open_falls_back_only_for_explicit_unsupported() {
    let unopened = |ordered| {
        let fs = completion_fault_filesystem(ordered);
        FsContext::new(Mountpoint::new_root(&fs).root_location()).unwrap()
    };
    let options = regular_create();
    let legacy = unopened(false);
    let policy = TerminalOpenPolicy::default();
    let opened = options
        .open_with_credentials(&legacy, "/slot", &policy)
        .unwrap()
        .into_file()
        .unwrap();
    assert!(opened.location().ptr_eq(&legacy.resolve("/slot").unwrap()));
    // Unsupported skipped terminal authorization and used checked-open.
    assert_eq!(*policy.searches.lock().unwrap(), 1);

    let ordered = unopened(true);
    let backend = ordered
        .root_dir()
        .entry()
        .downcast::<CompletionFaultDir>()
        .unwrap();
    for (path, error, attempts) in [
        ("/unsupported", VfsError::OperationNotSupported, 1),
        ("/slot", VfsError::Io, 2),
    ] {
        let policy = TerminalOpenPolicy::default();
        assert!(matches!(
            options.open_with_credentials(&ordered, path, &policy),
            Err(actual) if actual == error
        ));
        assert_eq!(*policy.searches.lock().unwrap(), 2);
        assert_eq!(backend.state.lock().unwrap().attempts, attempts);
    }
    assert!(matches!(
        ordered.resolve("/unsupported"),
        Err(VfsError::NotFound)
    ));
    assert_eq!(
        ordered.resolve("/slot").unwrap().node_type(),
        NodeType::RegularFile
    );
}

#[cfg(feature = "vfs")]
#[derive(Default)]
struct TerminalOpenPolicy {
    searches: Mutex<usize>,
    access_trace: Mutex<Option<Vec<(Location, NodePermission)>>>,
}

#[cfg(feature = "vfs")]
impl TerminalOpenPolicy {
    fn tracing() -> Self {
        Self {
            access_trace: Mutex::new(Some(Vec::new())),
            ..Default::default()
        }
    }

    fn assert_search_trace(&self, expected: &[&Location]) {
        let trace = self.access_trace.lock().unwrap();
        let actual: Vec<_> = trace
            .as_ref()
            .expect("enabled access trace")
            .iter()
            .filter(|(_, required)| required.bits() == NodePermission::OTHER_EXEC.bits())
            .map(|(location, _)| location)
            .collect();
        assert_eq!(
            actual.len(),
            expected.len(),
            "standalone search trace length"
        );
        for (index, (actual, expected)) in actual.iter().zip(expected).enumerate() {
            assert!(
                actual.ptr_eq(expected),
                "search {index}: wrong selected directory"
            );
        }
    }

    fn assert_create_write(&self, parent: &Location) {
        let trace = self.access_trace.lock().unwrap();
        let actual: Vec<_> = trace
            .as_ref()
            .expect("enabled access trace")
            .iter()
            .filter(|(_, required)| required.contains(NodePermission::OTHER_WRITE))
            .collect();
        assert_eq!(
            actual.len(),
            1,
            "create must check the terminal parent WRITE once"
        );
        assert!(actual[0].0.ptr_eq(parent));
    }
}

#[cfg(feature = "vfs")]
impl AccessPolicy for TerminalOpenPolicy {
    fn check_access(&self, location: &Location, required: NodePermission) -> VfsResult<()> {
        if let Some(trace) = self.access_trace.lock().unwrap().as_mut() {
            trace.push((location.clone(), required));
        }
        // Model a policy whose search override only applies to standalone EXEC.
        if required.bits() == NodePermission::OTHER_EXEC.bits() {
            *self.searches.lock().unwrap() += 1;
        } else if required.contains(NodePermission::OTHER_EXEC) {
            return Err(VfsError::PermissionDenied);
        }
        Ok(())
    }

    fn check_sticky_delete(&self, _: &Location, _: &Location) -> VfsResult<()> {
        Err(VfsError::OperationNotSupported)
    }

    fn check_hard_link(&self, _: &Location) -> VfsResult<()> {
        Err(VfsError::OperationNotSupported)
    }
}

// Supplies a real entry and injects only a post-install completion error.
// The VFS still owns reservation, dentry publication and error classification.
struct CompletionFaultDir {
    fs: Arc<SimpleFs>,
    node: SimpleFsNode,
    this: WeakDirEntry,
    gate: Option<Arc<ax_sync::Mutex<()>>>,
    state: Mutex<CompletionFaultState>,
}

#[derive(Default)]
struct CompletionFaultState {
    attempts: usize,
    file: Option<Arc<SimpleFile>>,
    #[cfg(feature = "vfs")]
    saw_missing_link: bool,
    #[cfg(feature = "vfs")]
    uncacheable_late_link: bool,
    #[cfg(feature = "vfs")]
    late_link_cache_checks: usize,
    #[cfg(feature = "vfs")]
    branch: Option<WeakDirEntry>,
    #[cfg(feature = "vfs")]
    branch_lookups: usize,
}

fn completion_fault_filesystem(ordered: bool) -> Filesystem {
    SimpleFs::new_with(
        crate::filesystem_domain(),
        String::from("terminal-completion-test"),
        0,
        move |fs| {
            let gate = ordered.then(|| Arc::new(ax_sync::Mutex::new(())));
            Arc::new(move |this| CompletionFaultDir::new(fs.clone(), this, gate.clone()))
        },
    )
}

impl CompletionFaultDir {
    fn new(
        fs: Arc<SimpleFs>,
        this: WeakDirEntry,
        gate: Option<Arc<ax_sync::Mutex<()>>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            node: SimpleFsNode::new(
                fs.clone(),
                NodeType::Directory,
                NodePermission::from_bits_truncate(0o777),
            ),
            fs,
            this,
            gate,
            state: Mutex::default(),
        })
    }

    fn entry(&self, file: Arc<SimpleFile>) -> DirEntry {
        DirEntry::new_file(
            FileNode::new(file),
            Reference::new(Some(self.this.upgrade().unwrap()), String::from("slot")),
        )
    }
}

impl NodeOps for CompletionFaultDir {
    fn inode(&self) -> u64 {
        self.node.inode()
    }

    fn metadata(&self) -> VfsResult<Metadata> {
        self.node.metadata()
    }

    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()> {
        self.node.update_metadata(update)
    }

    fn filesystem(&self) -> &dyn FilesystemOps {
        self.fs.as_ref()
    }

    fn sync(&self, _: bool) -> VfsResult<()> {
        Ok(())
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

impl DirNodeOps for CompletionFaultDir {
    fn read_dir(&self, _: DirectoryCursor, _: &mut dyn DirEntrySink) -> VfsResult<usize> {
        Err(VfsError::OperationNotSupported)
    }

    fn lookup(&self, name: ValidatedName<'_>) -> VfsResult<DirEntry> {
        #[cfg(feature = "vfs")]
        if name.as_str() == "branch" {
            return self
                .state
                .lock()
                .unwrap()
                .branch
                .as_ref()
                .and_then(WeakDirEntry::upgrade)
                .ok_or(VfsError::NotFound);
        }
        #[cfg(feature = "vfs")]
        if name.as_str() == "late-link" {
            // Deterministically observe a normal link appearing after lookup.
            let seen = &mut self.state.lock().unwrap().saw_missing_link;
            if !core::mem::replace(seen, true) {
                return Err(VfsError::NotFound);
            }
            return Ok(DirEntry::new_symlink(
                SimpleSymlink::new(self.fs.clone(), || Ok("absent")),
                Reference::new(
                    Some(self.this.upgrade().unwrap()),
                    String::from(name.as_str()),
                ),
            ));
        }
        if name.as_str() != "slot" {
            return Err(VfsError::NotFound);
        }
        let file = self
            .state
            .lock()
            .unwrap()
            .file
            .clone()
            .ok_or(VfsError::NotFound)?;
        Ok(self.entry(file))
    }

    #[cfg(feature = "vfs")]
    fn is_cacheable_child(&self, name: &str) -> bool {
        // Count VFS lookups even when the backing entry is already cached.
        if name == "branch" {
            self.state.lock().unwrap().branch_lookups += 1;
        } else if name == "late-link" {
            let mut state = self.state.lock().unwrap();
            if state.uncacheable_late_link {
                state.late_link_cache_checks += 1;
                return false;
            }
        }
        true
    }

    fn ordered_namespace(&self) -> Option<&Arc<ax_sync::Mutex<()>>> {
        self.gate.as_ref()
    }

    fn mut_ops(&self) -> VfsResult<&dyn DirMutOps> {
        Ok(self)
    }
}

impl DirMutOps for CompletionFaultDir {
    fn create_regular_with_outcome(
        &self,
        name: ValidatedName<'_>,
        attr: CreateAttr,
    ) -> axfs_ng_vfs::CreateOutcome {
        use axfs_ng_vfs::CreateOutcome;
        if name.as_str() == "uncertain" {
            self.state.lock().unwrap().attempts += 1;
            return CreateOutcome::Indeterminate(VfsError::OperationNotSupported);
        }
        // This fixture's remaining errors precede installation; successful
        // results separately record any completion failure.
        match self.create_with_outcome(name, CreateSpec::Regular, attr) {
            Ok(installed) => CreateOutcome::Installed(installed),
            Err(error) => CreateOutcome::NotInstalled(error),
        }
    }

    fn create(
        &self,
        name: ValidatedName<'_>,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> VfsResult<DirEntry> {
        self.create_with_outcome(name, spec, attr)?.into_result()
    }

    fn create_with_outcome(
        &self,
        name: ValidatedName<'_>,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> VfsResult<InstalledEntry> {
        let mut state = self.state.lock().unwrap();
        state.attempts += 1;
        if name.as_str() != "slot" || !matches!(spec, CreateSpec::Regular) {
            return Err(VfsError::OperationNotSupported);
        }
        if state.file.is_some() {
            return Err(VfsError::AlreadyExists);
        }
        let file = SimpleFile::new_regular(self.fs.clone(), || Ok(""));
        file.update_metadata(MetadataUpdate {
            mode: Some(attr.permission),
            owner: Some((attr.uid, attr.gid)),
            ..Default::default()
        })?;
        let entry = self.entry(file.clone());
        state.file = Some(file);
        Ok(InstalledEntry {
            entry,
            status: self.gate.as_ref().map_or(Ok(()), |_| Err(VfsError::Io)),
        })
    }

    fn link(&self, _: &str, _: &DirEntry) -> VfsResult<DirEntry> {
        Err(VfsError::OperationNotSupported)
    }

    fn unlink(&self, _: &str, _: bool) -> VfsResult<()> {
        Err(VfsError::OperationNotSupported)
    }

    fn rename(&self, _: &str, _: &DirNode, _: &str, _: RenameOptions) -> VfsResult<()> {
        Err(VfsError::OperationNotSupported)
    }
}
