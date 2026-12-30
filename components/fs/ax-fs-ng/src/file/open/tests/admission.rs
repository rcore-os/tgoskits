//! Path admission through the production walk, epoch and held-object APIs.
#[cfg(feature = "vfs")]
use alloc::vec::Vec;
use alloc::{string::String, sync::Arc};
use core::{any::Any, ops::ControlFlow};
use std::sync::Mutex;

use axfs_ng_vfs::{
    AccessPolicy, AllowAllPolicy, CanonicalSlot, CreateAttr, CreateSpec, DirEntry, DirEntrySink,
    DirNodeOps, DirectoryCursor, FileNode, Filesystem, FilesystemOps, InstallEffect, Location,
    Metadata, MetadataUpdate, Mountpoint, NameKey, NamespaceAccess, NamespaceDirMutOps,
    NamespaceOutcome, NamespaceWrite, NodeOps, NodePermission, NodeType, Reference, RemoveEffect,
    RenameEffect, RenameOptions, VfsDomain, VfsError, VfsResult, WeakDirEntry,
    path::Path,
    tree::{SimpleFile, SimpleFs, SimpleFsNode},
};

use super::{FsContext, OpenOptions, ResolveFlags, WalkError, WalkTarget, credentials};
use crate::fs_core::{DefaultLinkResolver, LinkResolver, PreparedPath};

fn regular_create() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true).create(true).direct(true);
    options.no_follow = true;
    options.mode = 0o600;
    options.user = Some((1000, 1000));
    options
}

fn prepare(fs: &FsContext, options: &OpenOptions, path: &str) -> PreparedPath {
    options
        .prepare_open(
            fs,
            Path::new(path),
            &AllowAllPolicy,
            ResolveFlags::empty(),
            &mut DefaultLinkResolver as &mut dyn LinkResolver,
        )
        .unwrap()
}

#[test]
fn prepare_is_read_only_and_admission_selects_the_exact_binding() {
    let root = crate::test_memory::isolated_root();
    let parent = root
        .create(
            "dir",
            CreateSpec::Directory,
            CreateAttr::new(NodePermission::from_bits_truncate(0o755), 1000, 1000),
        )
        .unwrap();
    let fs = FsContext::new(root).unwrap();
    let options = regular_create();
    let missing = prepare(&fs, &options, "dir/slot");
    assert!(
        matches!(&missing.target, WalkTarget::Missing { parent: actual, name }
        if actual.ptr_eq(&parent) && name.as_ref() == "slot")
    );
    assert!(matches!(fs.resolve("dir/slot"), Err(VfsError::NotFound)));
    assert!(matches!(
        options.admit(
            prepare(&fs, &options, "dir/slot"),
            &credentials(2000, 2000, &[])
        ),
        Err(WalkError::Failure(VfsError::PermissionDenied))
    ));
    let ControlFlow::Continue(admitted) = options.admit(missing, &AllowAllPolicy).unwrap();
    assert!(admitted.newly_created);
    let opened = options
        .open_admitted(admitted)
        .unwrap()
        .into_file()
        .unwrap();
    let created = fs.resolve("dir/slot").unwrap();
    assert!(opened.location().ptr_eq(&created));
    let metadata = created.metadata().unwrap();
    assert_eq!(
        (metadata.uid, metadata.gid, metadata.mode.bits()),
        (1000, 1000, 0o600)
    );

    // A prepared existing target cannot silently select a same-name replacement.
    let existing = prepare(&fs, &options, "dir/slot");
    parent.rename("slot", &parent, "moved").unwrap();
    parent
        .create(
            "slot",
            CreateSpec::Regular,
            CreateAttr::new(NodePermission::from_bits_truncate(0o644), 0, 0),
        )
        .unwrap();
    assert!(matches!(
        options.admit(existing, &AllowAllPolicy),
        Err(WalkError::Changed(_))
    ));
    assert!(
        opened
            .location()
            .ptr_eq(&parent.lookup_no_follow("moved").unwrap())
    );
    assert!(
        !opened
            .location()
            .ptr_eq(&parent.lookup_no_follow("slot").unwrap())
    );
}

#[test]
fn epoch_changes_are_rejected_before_mutation_and_admitted_io_does_not_rewalk() {
    let root = crate::test_memory::isolated_root();
    let fs = FsContext::new(root.clone()).unwrap();
    let options = regular_create();
    let missing = prepare(&fs, &options, "missing");
    root.create(
        "other",
        CreateSpec::Regular,
        CreateAttr::new(NodePermission::default(), 0, 0),
    )
    .unwrap();
    assert!(matches!(
        options.admit(missing, &AllowAllPolicy),
        Err(WalkError::Changed(_))
    ));
    assert!(matches!(fs.resolve("missing"), Err(VfsError::NotFound)));

    let original = root.lookup_no_follow("other").unwrap();
    let mut truncate = OpenOptions::new();
    truncate.read(true).truncate(true).direct(true);
    let prepared = prepare(&fs, &truncate, "other");
    let ControlFlow::Continue(admitted) = truncate.admit(prepared, &AllowAllPolicy).unwrap();
    original.entry().as_file().unwrap().set_len(12).unwrap();
    root.rename("other", &root, "moved").unwrap();
    let replacement = root
        .create(
            "other",
            CreateSpec::Regular,
            CreateAttr::new(NodePermission::default(), 0, 0),
        )
        .unwrap();
    replacement.entry().as_file().unwrap().set_len(24).unwrap();
    let opened = truncate
        .open_admitted(admitted)
        .unwrap()
        .into_file()
        .unwrap();
    assert!(opened.location().ptr_eq(&original));
    assert_eq!(original.metadata().unwrap().size, 0);
    assert_eq!(replacement.metadata().unwrap().size, 24);
}

#[test]
fn policy_and_resolver_can_reenter_namespace_outside_the_gate() {
    let root = crate::test_memory::isolated_root();
    let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0);
    let file = root.create("file", CreateSpec::Regular, attr).unwrap();
    root.create("link", CreateSpec::Symlink { target: "file" }, attr)
        .unwrap();
    struct Policy;
    impl AccessPolicy for Policy {
        fn check_sticky_delete(&self, _: &Location, _: &Location) -> VfsResult<()> {
            Ok(())
        }
        fn check_hard_link(&self, _: &Location) -> VfsResult<()> {
            Ok(())
        }
        fn check_access(&self, loc: &Location, _: NodePermission) -> VfsResult<()> {
            let _read = loc.mountpoint().domain().read_namespace();
            Ok(())
        }
    }
    struct Resolver {
        calls: usize,
    }
    impl LinkResolver for Resolver {
        fn resolve_link(
            &mut self,
            loc: &Location,
        ) -> VfsResult<crate::fs_core::walk::FollowTarget> {
            self.calls += 1;
            // Force a publication between the link and its target lookup.
            if self.calls == 1 {
                drop(loc.mountpoint().domain().write_namespace());
            }
            Ok(crate::fs_core::walk::FollowTarget::Path("file".into()))
        }
    }
    let fs = FsContext::new(root).unwrap();
    let mut options = OpenOptions::new();
    options.read(true).direct(true);
    let mut resolver = Resolver { calls: 0 };
    assert!(matches!(
        options.open_with_options(&fs, "link", &Policy, ResolveFlags::BENEATH, &mut resolver),
        Err(VfsError::WouldBlock)
    ));
    assert_eq!(resolver.calls, 1);
    resolver.calls = 0;
    let ControlFlow::Continue(opened) = options
        .open_with_options(&fs, "link", &Policy, ResolveFlags::empty(), &mut resolver)
        .unwrap();
    assert_eq!(resolver.calls, 2);
    assert!(opened.into_file().unwrap().location().ptr_eq(&file));
    resolver.calls = 0;
    let found = fs
        .resolve_with_options("link", ResolveFlags::empty(), &mut resolver)
        .unwrap();
    assert_eq!(resolver.calls, 2);
    assert!(found.ptr_eq(&file));
}
#[cfg(feature = "vfs")]
#[test]
fn scoped_create_admits_relative_links_and_recorded_parent_steps() {
    let root = crate::test_memory::isolated_root();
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

    let fs = FsContext::new(root)
        .unwrap()
        .with_current_dir(start)
        .unwrap();
    let mut options = regular_create();
    options.no_follow = false;
    let open = |options: &OpenOptions, path, flags, policy: &dyn AccessPolicy| {
        options.open_with_options_and_status(&fs, path, policy, flags, fs.link_resolver().as_mut())
    };

    for (path, name, flags, searches) in [
        ("entry/file", "file", ResolveFlags::BENEATH, 8),
        (
            "first/side/../second/parent",
            "parent",
            ResolveFlags::IN_ROOT,
            6,
        ),
    ] {
        let policy = TerminalOpenPolicy::default();
        let ControlFlow::Continue((opened, created)) =
            open(&options, path, flags, &policy).unwrap();
        assert!(created);
        assert!(
            opened
                .into_file()
                .unwrap()
                .location()
                .ptr_eq(&second.lookup_no_follow(name).unwrap())
        );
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
    let root = crate::test_memory::isolated_root();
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
    let fs = FsContext::new(root)
        .unwrap()
        .with_current_dir(start)
        .unwrap();
    let open = |options: &OpenOptions, path, flags, policy: &dyn AccessPolicy| {
        options.open_with_options_and_status(&fs, path, policy, flags, fs.link_resolver().as_mut())
    };

    let mut options = regular_create();
    options.no_follow = false;
    let policy = TerminalOpenPolicy::default();
    let ControlFlow::Continue((opened, created)) =
        open(&options, "present", ResolveFlags::BENEATH, &policy).unwrap();
    assert!(!created);
    assert!(opened.into_file().unwrap().location().ptr_eq(&existing));
    assert_eq!(*policy.searches.lock().unwrap(), 3);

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
        open(&options, "dangling", ResolveFlags::IN_ROOT, &policy).unwrap();
    assert!(created);
    assert!(
        opened
            .into_file()
            .unwrap()
            .location()
            .ptr_eq(&dir.lookup_no_follow("new").unwrap())
    );
    assert_eq!(*policy.searches.lock().unwrap(), 4);
}

#[cfg(feature = "vfs")]
#[test]
fn scoped_create_admits_mount_crossing_and_return() {
    let root = crate::test_memory::isolated_root();
    let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 1000, 1000);
    let mount_at = root.create("mounted", CreateSpec::Directory, attr).unwrap();
    let mounted = mount_at
        .mount(&crate::test_memory::tmpfs_in(root.mountpoint().domain()))
        .unwrap()
        .root_location();
    let mounted = mounted
        .mount(&crate::test_memory::tmpfs_in(root.mountpoint().domain()))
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
        .with_current_dir(root.clone())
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
        .unwrap();
    let file = opened.into_file().unwrap();
    assert!(
        created
            && file
                .location()
                .ptr_eq(&dir.lookup_no_follow("file").unwrap())
    );
    assert_eq!(*policy.searches.lock().unwrap(), 4);

    for (snapshot, path, flags, parent, name, searches) in [
        (
            fs.clone(),
            "mounted/../landing/up",
            ResolveFlags::BENEATH,
            &landing,
            "up",
            5,
        ),
        (
            fs.clone(),
            "mounted/return/reset",
            ResolveFlags::IN_ROOT,
            &landing,
            "reset",
            6,
        ),
        (
            fs.with_current_dir(mounted.clone()).unwrap(),
            "/../dir/pinned",
            ResolveFlags::IN_ROOT | ResolveFlags::NO_XDEV,
            &dir,
            "pinned",
            4,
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
            .unwrap();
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
        .unwrap();
    assert!(created);
    assert!(
        opened
            .into_file()
            .unwrap()
            .location()
            .ptr_eq(&landing.lookup_no_follow("from-cwd").unwrap())
    );
    policy.assert_search_trace(&[cwd.current_dir(), &root, &landing, &landing]);
    policy.assert_create_write(&landing);
}

#[cfg(feature = "vfs")]
#[test]
fn covered_snapshot_open_keeps_the_original_start() {
    for mount_root in [false, true] {
        let root = crate::test_memory::isolated_root();
        let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 1000, 1000);
        let start = root.create("start", CreateSpec::Directory, attr).unwrap();
        let start = if mount_root {
            start
                .mount(&crate::test_memory::tmpfs_in(root.mountpoint().domain()))
                .unwrap()
                .root_location()
        } else {
            start
        };
        let inner = start.create("inner", CreateSpec::Directory, attr).unwrap();
        let mount_at = start
            .create("mounted", CreateSpec::Directory, attr)
            .unwrap();
        mount_at
            .mount(&crate::test_memory::tmpfs_in(root.mountpoint().domain()))
            .unwrap();
        start
            .create("link", CreateSpec::Symlink { target: "//inner/" }, attr)
            .unwrap();
        let lower = start.create("file", CreateSpec::Regular, attr).unwrap();
        let fs = FsContext::new(root.clone()).unwrap();
        let cwd = fs.with_current_dir(start.clone()).unwrap();
        let cover = start
            .mount(&crate::test_memory::tmpfs_in(root.mountpoint().domain()))
            .unwrap()
            .root_location();
        let cover = cover
            .mount(&crate::test_memory::tmpfs_in(root.mountpoint().domain()))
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
            open(&options, &cwd, "file", ResolveFlags::BENEATH, &policy).unwrap();
        let file = opened.into_file().unwrap();
        assert!(!created && file.location().ptr_eq(&lower) && !file.location().ptr_eq(&upper));
        assert_eq!(*policy.searches.lock().unwrap(), 1);

        options.create(true);
        for (fs, path, parent, name, flags, searches) in [
            (&cwd, "cwd-new", &start, "cwd-new", ResolveFlags::empty(), 2),
            (
                &cwd,
                "./inner/fd-new",
                &inner,
                "fd-new",
                ResolveFlags::IN_ROOT | ResolveFlags::NO_XDEV,
                3,
            ),
            (
                &cwd,
                "mounted/../link/mixed",
                &inner,
                "mixed",
                ResolveFlags::IN_ROOT,
                6,
            ),
        ] {
            let policy = TerminalOpenPolicy::default();
            let ControlFlow::Continue((opened, created)) =
                open(&options, fs, path, flags, &policy).unwrap();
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
    let root = crate::test_memory::isolated_root();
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
        .with_current_dir(root.clone())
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
    for (path, name, searches) in [("slash/a", "a", 5), ("dot/b", "b", 6)] {
        let policy = TerminalOpenPolicy::default();
        let ControlFlow::Continue((opened, created)) = open(path, &policy).unwrap();
        assert!(created);
        assert!(
            opened
                .into_file()
                .unwrap()
                .location()
                .ptr_eq(&dir.lookup_no_follow(name).unwrap())
        );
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
    let root = crate::test_memory::isolated_root();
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
        .with_current_dir(logical_root)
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
        let ControlFlow::Continue((opened, created)) = open(path, flags, &policy).unwrap();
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
        assert_eq!(*policy.searches.lock().unwrap(), 6, "{path}");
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

struct CompletionFaultDir {
    fs: Arc<SimpleFs>,
    node: SimpleFsNode,
    this: WeakDirEntry,
    state: Mutex<(usize, Option<DirEntry>)>,
}

fn completion_fault_filesystem() -> Filesystem {
    SimpleFs::new_with(
        &VfsDomain::new(),
        String::from("completion-test"),
        0,
        |fs| {
            Arc::new(move |this| {
                Arc::new(CompletionFaultDir {
                    node: SimpleFsNode::new(
                        fs.clone(),
                        NodeType::Directory,
                        NodePermission::from_bits_truncate(0o777),
                    ),
                    fs: fs.clone(),
                    this,
                    state: Mutex::new((0, None)),
                })
            })
        },
    )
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
    fn metadata_lock(&self) -> Option<&axfs_ng_vfs::InodeLock> {
        self.node.metadata_lock()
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
    fn lookup_in(&self, _: NamespaceAccess<'_>, key: &NameKey) -> VfsResult<DirEntry> {
        if key.as_str() != "slot" {
            return Err(VfsError::NotFound);
        }
        self.state
            .lock()
            .unwrap()
            .1
            .clone()
            .ok_or(VfsError::NotFound)
    }
    fn namespace_mut_ops(&self) -> VfsResult<&dyn NamespaceDirMutOps> {
        Ok(self)
    }
}

impl NamespaceDirMutOps for CompletionFaultDir {
    fn create_in(
        &self,
        _: &mut NamespaceWrite<'_>,
        slot: &CanonicalSlot<'_>,
        _: CreateSpec<'_>,
        _: CreateAttr,
    ) -> NamespaceOutcome<InstallEffect> {
        let mut state = self.state.lock().unwrap();
        state.0 += 1;
        if slot.key().as_str() == "unsupported" {
            return NamespaceOutcome::rejected(
                InstallEffect::Unchanged,
                VfsError::OperationNotSupported,
            );
        }
        if slot.key().as_str() == "uncertain" {
            return NamespaceOutcome::rejected(
                InstallEffect::Indeterminate,
                VfsError::OperationNotSupported,
            );
        }
        let entry = DirEntry::new_file(
            FileNode::new(SimpleFile::new_regular(self.fs.clone(), || Ok(""))),
            Reference::new(
                Some(self.this.upgrade().unwrap()),
                slot.key().as_str().into(),
            ),
        );
        state.1 = Some(entry.clone());
        // Deliberately EAGAIN after installation: the high-level retry loop
        // must not interpret this backend status as a pre-mutation race.
        NamespaceOutcome {
            effect: InstallEffect::Installed(entry),
            status: Err(VfsError::WouldBlock),
        }
    }
    fn link_in(
        &self,
        _: &mut NamespaceWrite<'_>,
        _: &CanonicalSlot<'_>,
        _: &DirEntry,
    ) -> NamespaceOutcome<InstallEffect> {
        unreachable!()
    }
    fn unlink_in(
        &self,
        _: &mut NamespaceWrite<'_>,
        _: &CanonicalSlot<'_>,
    ) -> NamespaceOutcome<RemoveEffect> {
        unreachable!()
    }
    fn rename_in(
        &self,
        _: &mut NamespaceWrite<'_>,
        _: &CanonicalSlot<'_>,
        _: &CanonicalSlot<'_>,
        _: RenameOptions,
    ) -> NamespaceOutcome<RenameEffect> {
        unreachable!()
    }
}

#[test]
fn committed_and_indeterminate_status_never_retry_creation() {
    let filesystem = completion_fault_filesystem();
    let root = Mountpoint::new_root(&filesystem).root_location();
    let backend = root.entry().downcast::<CompletionFaultDir>().unwrap();
    let fs = FsContext::new(root.clone()).unwrap();
    let options = regular_create();
    for (name, expected) in [
        ("unsupported", VfsError::OperationNotSupported),
        ("slot", VfsError::WouldBlock),
        ("uncertain", VfsError::Io),
    ] {
        let before = backend.state.lock().unwrap().0;
        assert!(
            matches!(options.open_with_credentials(&fs, name, &AllowAllPolicy),
            Err(actual) if actual == expected)
        );
        assert_eq!(backend.state.lock().unwrap().0, before + 1);
    }
    let installed = fs.resolve("slot").unwrap();
    assert!(
        installed
            .entry()
            .ptr_eq(backend.state.lock().unwrap().1.as_ref().unwrap())
    );
}

#[test]
fn readonly_schema_rejects_scoped_creation_before_install() {
    // SimpleDir explicitly denies mutation, including a scoped regular create.
    use axfs_ng_vfs::tree::{DirSchema, SimpleDir};
    let fs = SimpleFs::new_with(&VfsDomain::new(), "unsupported".into(), 0, |fs| {
        SimpleDir::new_maker(fs, Arc::new(DirSchema::new()))
    });
    let root = Mountpoint::new_root(&fs).root_location();
    let context = FsContext::new(root.clone()).unwrap();
    assert!(matches!(
        regular_create().open_with_options(
            &context,
            "slot",
            &AllowAllPolicy,
            ResolveFlags::BENEATH,
            &mut DefaultLinkResolver as &mut dyn LinkResolver
        ),
        Err(VfsError::OperationNotPermitted)
    ));
    assert!(matches!(
        root.lookup_no_follow("slot"),
        Err(VfsError::NotFound)
    ));
}

#[cfg(feature = "vfs")]
#[test]
fn relative_start_searches_actual_directories_not_unvisited_ancestors() {
    let root = crate::test_memory::isolated_root();
    let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 1000, 1000);
    let enclosing = root
        .create("enclosing", CreateSpec::Directory, attr)
        .unwrap();
    let start = enclosing
        .create("start", CreateSpec::Directory, attr)
        .unwrap();
    let branch = start.create("branch", CreateSpec::Directory, attr).unwrap();
    let fs = FsContext::new(root)
        .unwrap()
        .with_current_dir(start.clone())
        .unwrap();
    enclosing
        .update_metadata(MetadataUpdate {
            mode: Some(NodePermission::empty()),
            ..Default::default()
        })
        .unwrap();
    let policy = TerminalOpenPolicy::tracing();
    let mut options = regular_create();
    options.create_new(true);
    let ControlFlow::Continue((opened, true)) = options
        .open_with_options_and_status(
            &fs,
            "branch/new",
            &policy,
            ResolveFlags::BENEATH,
            &mut DefaultLinkResolver as &mut dyn LinkResolver,
        )
        .unwrap()
    else {
        panic!("expected creation below held dirfd")
    };
    assert!(
        opened
            .into_file()
            .unwrap()
            .location()
            .ptr_eq(&branch.lookup_no_follow("new").unwrap())
    );
    policy.assert_search_trace(&[&start, &branch, &branch]);
    policy.assert_create_write(&branch);
    // Real credentials also ignore an ancestor that the path did not traverse.
    let owner = credentials(1000, 1000, &[]);
    assert!(
        options
            .open_with_credentials(&fs, "branch/owner", &owner)
            .is_ok()
    );

    branch.mountpoint().set_readonly(true).unwrap();
    assert_eq!(
        options
            .open_with_credentials(&fs, "branch/readonly", &owner)
            .err(),
        Some(VfsError::ReadOnlyFilesystem)
    );
    assert!(matches!(
        branch.lookup_no_follow("readonly"),
        Err(VfsError::NotFound)
    ));
}

#[test]
fn path_only_ignores_creation_and_io_flags_without_mutating() {
    let root = crate::test_memory::isolated_root();
    let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o600), 0, 0);
    let existing = root.create("existing", CreateSpec::Regular, attr).unwrap();
    existing.entry().as_file().unwrap().set_len(17).unwrap();
    let fs = FsContext::new(root.clone()).unwrap();
    root.mountpoint().set_readonly(true).unwrap();
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .truncate(true)
        .create(true)
        .create_new(true);
    options.path = true;
    let opened = options
        .open_with_credentials(&fs, "existing", &AllowAllPolicy)
        .unwrap()
        .into_file()
        .unwrap();
    assert!(opened.location().ptr_eq(&existing));
    assert!(opened.is_path());
    assert_eq!(existing.metadata().unwrap().size, 17);
    assert!(matches!(
        options.open_with_credentials(&fs, ".", &AllowAllPolicy),
        Ok(super::OpenResult::Dir(_))
    ));
    assert_eq!(
        options
            .open_with_credentials(&fs, "missing", &AllowAllPolicy)
            .err(),
        Some(VfsError::NotFound)
    );
    assert!(matches!(
        root.lookup_no_follow("missing"),
        Err(VfsError::NotFound)
    ));
}

#[cfg(feature = "native-resident")]
#[test]
fn returned_descriptions_retain_admission_until_the_last_consumer() {
    use axfs_ramfs::{MemoryFs, MemoryKind};

    let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0);
    for directory in [false, true] {
        let anchor = crate::test_memory::isolated_root();
        let at = anchor.create("mnt", CreateSpec::Directory, attr).unwrap();
        // Exercise the qualified native data owner, not test_memory's
        // intentionally opaque FileStorage adapter.
        let (filesystem, _) = MemoryFs::create(
            anchor.mountpoint().domain(),
            MemoryKind::Tmpfs {
                bytes: None,
                inodes: None,
            },
            crate::file::resident_file,
        );
        let root = at.mount(&filesystem).unwrap().root_location();
        root.create("file", CreateSpec::Regular, attr).unwrap();
        let context = FsContext::new(anchor).unwrap();
        let mut options = OpenOptions::new();
        options.read(true).direct(true).directory(directory);
        let opened = options
            .open(&context, if directory { "mnt" } else { "mnt/file" })
            .unwrap();
        assert_eq!(root.unmount(), Err(VfsError::ResourceBusy));
        if directory {
            let super::OpenResult::Dir(pin) = opened else {
                panic!("expected directory")
            };
            let description = crate::fops::Directory::from_pinned(pin).unwrap();
            let dirfd = description.dir_handle();
            drop(description);
            assert_eq!(root.unmount(), Err(VfsError::ResourceBusy));
            assert!(dirfd.location().ptr_eq(&root));
            drop(dirfd);
        } else {
            let file = opened.into_file().unwrap();
            let data = crate::file::FileDataHandle::from_prepared_backing(&file).unwrap();
            drop(file);
            assert_eq!(root.unmount(), Err(VfsError::ResourceBusy));
            let alias = data.clone();
            drop(data);
            assert_eq!(root.unmount(), Err(VfsError::ResourceBusy));
            drop(alias);
        }
        assert_eq!(root.unmount(), Ok(()));
    }
}

#[test]
fn failed_open_releases_the_admitted_mount_lease() {
    let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0);
    let anchor = crate::test_memory::isolated_root();
    let at = anchor.create("mnt", CreateSpec::Directory, attr).unwrap();
    let root = at
        .mount(&crate::test_memory::tmpfs_in(anchor.mountpoint().domain()))
        .unwrap()
        .root_location();
    let file = root.create("file", CreateSpec::Regular, attr).unwrap();
    let context = FsContext::new(anchor).unwrap();
    let executable = crate::file::ExecutableFile::acquire(file).unwrap();
    let mut options = OpenOptions::new();
    options.read(true).write(true).truncate(true);
    assert_eq!(
        options.open(&context, "mnt/file").err(),
        Some(VfsError::TextFileBusy)
    );
    drop(executable);
    assert_eq!(root.unmount(), Ok(()));
}

#[test]
fn mount_lease_outlives_backend_close_callbacks() {
    use axfs_ng_vfs::NodeFlags;

    use crate::file::OpenedFileIo;
    struct ClosingIo {
        root: Location,
        observed: Arc<Mutex<Option<VfsResult<()>>>>,
    }
    impl Drop for ClosingIo {
        fn drop(&mut self) {
            *self.observed.lock().unwrap() = Some(self.root.unmount());
        }
    }
    impl OpenedFileIo for ClosingIo {
        fn len(&self) -> VfsResult<u64> {
            Ok(0)
        }
        fn flags(&self) -> NodeFlags {
            NodeFlags::empty()
        }
        fn read_at(&self, _: &mut [u8], _: u64) -> VfsResult<usize> {
            Ok(0)
        }
        fn write_at(&self, _: &[u8], _: u64) -> VfsResult<usize> {
            Ok(0)
        }
        fn sync(&self, _: bool) -> VfsResult<()> {
            Ok(())
        }
    }
    let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0);
    let anchor = crate::test_memory::isolated_root();
    let at = anchor.create("mnt", CreateSpec::Directory, attr).unwrap();
    let root = at
        .mount(&crate::test_memory::tmpfs_in(anchor.mountpoint().domain()))
        .unwrap()
        .root_location();
    root.create("file", CreateSpec::Regular, attr).unwrap();
    let context = FsContext::new(anchor).unwrap();
    let file = OpenOptions::new()
        .read(true)
        .direct(true)
        .open(&context, "mnt/file")
        .unwrap()
        .into_file()
        .unwrap();
    let observed = Arc::new(Mutex::new(None));
    let file = file.bind_opened_io(Arc::new(ClosingIo {
        root: root.clone(),
        observed: observed.clone(),
    }));
    drop(file);
    assert_eq!(*observed.lock().unwrap(), Some(Err(VfsError::ResourceBusy)));
    assert_eq!(root.unmount(), Ok(()));
}

#[test]
fn unrestricted_operations_fall_back_under_sustained_epoch_churn() {
    use core::cell::Cell;

    let root = crate::test_memory::isolated_root();
    let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0);
    let dir = root.create("dir", CreateSpec::Directory, attr).unwrap();
    let existing = dir.create("target", CreateSpec::Regular, attr).unwrap();
    root.create(
        "link",
        CreateSpec::Symlink {
            target: "dir/target",
        },
        attr,
    )
    .unwrap();
    let fs = FsContext::new(root.clone()).unwrap();

    // Advance the global domain epoch whenever policy is invoked outside a
    // writer gate (strictly > 8 consecutive publications across these calls).
    // `create_checked_in`/`unlink_checked_in` also recheck held objects inside
    // `NamespaceWrite` (where `namespace_epoch` is odd) and must not reenter.
    struct ChurnPolicy {
        bumps: Cell<usize>,
        require_unlocked: bool,
    }
    impl AccessPolicy for ChurnPolicy {
        fn check_access(&self, loc: &Location, _: NodePermission) -> VfsResult<()> {
            let domain = loc.mountpoint().domain();
            let writer_active = domain.namespace_epoch() & 1 != 0;
            if self.require_unlocked {
                assert!(
                    !writer_active,
                    "open/walk policy must never run while NamespaceWrite is held"
                );
            }
            if !writer_active {
                self.bumps.set(self.bumps.get() + 1);
                drop(domain.write_namespace());
            }
            Ok(())
        }
        fn check_sticky_delete(&self, _: &Location, _: &Location) -> VfsResult<()> {
            Ok(())
        }
        fn check_hard_link(&self, _: &Location) -> VfsResult<()> {
            Ok(())
        }
    }

    struct ChurnResolver {
        calls: usize,
    }
    impl LinkResolver for ChurnResolver {
        fn resolve_link(
            &mut self,
            loc: &Location,
        ) -> VfsResult<crate::fs_core::walk::FollowTarget> {
            self.calls += 1;
            let domain = loc.mountpoint().domain();
            assert_eq!(
                domain.namespace_epoch() & 1,
                0,
                "resolver must never run while NamespaceWrite is held"
            );
            drop(domain.write_namespace());
            Ok(crate::fs_core::walk::FollowTarget::Path(
                "dir/target".into(),
            ))
        }
    }

    let open_policy = ChurnPolicy {
        bumps: Cell::new(0),
        require_unlocked: true,
    };
    let mutation_policy = ChurnPolicy {
        bumps: Cell::new(0),
        require_unlocked: false,
    };
    let mut create_opts = regular_create();
    create_opts.user = Some((0, 0));

    // Ordinary open(O_CREAT) must fall back to guarded mode and succeed.
    let ControlFlow::Continue((opened, created)) = create_opts
        .open_with_options_and_status(
            &fs,
            "dir/created",
            &open_policy,
            ResolveFlags::empty(),
            fs.link_resolver().as_mut(),
        )
        .unwrap();
    assert!(created);
    let created_loc = opened.into_file().unwrap().location().clone();
    assert!(created_loc.ptr_eq(&dir.lookup_no_follow("created").unwrap()));

    // Ordinary open of existing file must succeed under continuous epoch churn.
    let ControlFlow::Continue((opened_existing, created_existing)) = create_opts
        .open_with_options_and_status(
            &fs,
            "dir/created",
            &open_policy,
            ResolveFlags::empty(),
            fs.link_resolver().as_mut(),
        )
        .unwrap();
    assert!(!created_existing);
    assert!(
        opened_existing
            .into_file()
            .unwrap()
            .location()
            .ptr_eq(&created_loc)
    );

    // Ordinary directory mutations (create_dir, remove_file, remove_dir) must not
    // leak WouldBlock under sustained unrelated epoch churn.
    let sub = fs
        .create_dir(
            "dir/sub",
            NodePermission::from_bits_truncate(0o755),
            0,
            0,
            &mutation_policy,
        )
        .unwrap();
    assert!(sub.ptr_eq(&dir.lookup_no_follow("sub").unwrap()));
    fs.remove_file("dir/created", &mutation_policy).unwrap();
    fs.remove_dir("dir/sub", &mutation_policy).unwrap();
    assert!(matches!(
        dir.lookup_no_follow("created"),
        Err(VfsError::NotFound)
    ));
    assert!(matches!(
        dir.lookup_no_follow("sub"),
        Err(VfsError::NotFound)
    ));

    // Unrestricted resolve and symlink resolution from cwd must succeed.
    let mut resolver = ChurnResolver { calls: 0 };
    let found = fs
        .resolve_with_options("link", ResolveFlags::empty(), &mut resolver)
        .unwrap();
    assert!(found.ptr_eq(&existing));
    let link_loc = root.lookup_no_follow("link").unwrap();
    let mut followed = 0;
    let resolved_link = fs
        .try_resolve_symlink_checked(link_loc, &mut followed, |loc| {
            open_policy.check_access(loc, NodePermission::OTHER_EXEC)
        })
        .unwrap();
    assert!(resolved_link.ptr_eq(&existing));

    // Confirm >8 epoch bumps actually occurred across these calls.
    assert!(open_policy.bumps.get() + mutation_policy.bumps.get() > 8);

    // Non-scoped restriction flags (NO_SYMLINKS / NO_MAGICLINKS / NO_XDEV) must
    // also fall back to guarded mode under unrelated epoch churn while still
    // enforcing their path restrictions.
    let mount_at = root.create("mnt", CreateSpec::Directory, attr).unwrap();
    let mounted = mount_at
        .mount(&crate::test_memory::tmpfs_in(root.mountpoint().domain()))
        .unwrap()
        .root_location();
    mounted.create("inside", CreateSpec::Regular, attr).unwrap();
    let mut non_scoped_opts = OpenOptions::new();
    non_scoped_opts.read(true).direct(true);
    let ControlFlow::Continue(opened_non_scoped) = non_scoped_opts
        .open_with_options(
            &fs,
            "dir/target",
            &open_policy,
            ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS | ResolveFlags::NO_XDEV,
            fs.link_resolver().as_mut(),
        )
        .unwrap();
    assert!(
        opened_non_scoped
            .into_file()
            .unwrap()
            .location()
            .ptr_eq(&existing)
    );
    assert!(matches!(
        non_scoped_opts.open_with_options(
            &fs,
            "link",
            &open_policy,
            ResolveFlags::NO_SYMLINKS,
            fs.link_resolver().as_mut(),
        ),
        Err(VfsError::FilesystemLoop)
    ));
    assert!(matches!(
        non_scoped_opts.open_with_options(
            &fs,
            "mnt/inside",
            &open_policy,
            ResolveFlags::NO_XDEV,
            fs.link_resolver().as_mut(),
        ),
        Err(VfsError::CrossesDevices)
    ));

    // Scoped flags (BENEATH / IN_ROOT) must still reject concurrent epoch
    // changes on attempt 1 rather than relaxing containment proofs.
    let mut follow_opts = create_opts.clone();
    follow_opts.no_follow = false;
    let mut restricted_resolver = ChurnResolver { calls: 0 };
    assert!(matches!(
        follow_opts.open_with_options(
            &fs,
            "link",
            &AllowAllPolicy,
            ResolveFlags::BENEATH,
            &mut restricted_resolver,
        ),
        Err(VfsError::WouldBlock)
    ));
    assert_eq!(restricted_resolver.calls, 1);
}

#[test]
fn guarded_open_create_handles_concurrent_same_slot_install() {
    use core::cell::Cell;

    let root = crate::test_memory::isolated_root();
    let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0);
    let dir = root.create("dir", CreateSpec::Directory, attr).unwrap();
    let fs = FsContext::new(root).unwrap();

    // Force optimistic attempts to fail by bumping the epoch on the first two
    // write checks, then install the target file on the third (guarded) write
    // check right before admit acquires write_namespace().
    struct RaceCreatePolicy {
        write_checks: Cell<usize>,
        name: &'static str,
        installed: Mutex<Option<Location>>,
    }
    impl AccessPolicy for RaceCreatePolicy {
        fn check_access(&self, loc: &Location, required: NodePermission) -> VfsResult<()> {
            let domain = loc.mountpoint().domain();
            assert_eq!(
                domain.namespace_epoch() & 1,
                0,
                "open admission policy must run outside NamespaceWrite"
            );
            if required.contains(NodePermission::OTHER_WRITE) {
                let n = self.write_checks.get() + 1;
                self.write_checks.set(n);
                if n <= 2 {
                    drop(domain.write_namespace());
                } else if n == 3 {
                    let created = loc
                        .create(
                            self.name,
                            CreateSpec::Regular,
                            CreateAttr::new(NodePermission::from_bits_truncate(0o644), 0, 0),
                        )
                        .unwrap();
                    *self.installed.lock().unwrap() = Some(created);
                }
            } else if required.contains(NodePermission::OTHER_READ) {
                // Keep bumping the epoch during existing-file admission too so
                // guarded mode is proven to admit the racing file without
                // requiring an unchanged global epoch.
                drop(domain.write_namespace());
            }
            Ok(())
        }
        fn check_sticky_delete(&self, _: &Location, _: &Location) -> VfsResult<()> {
            Ok(())
        }
        fn check_hard_link(&self, _: &Location) -> VfsResult<()> {
            Ok(())
        }
    }

    let mut options = regular_create();
    options.user = Some((0, 0));

    let race_open = RaceCreatePolicy {
        write_checks: Cell::new(0),
        name: "raced",
        installed: Mutex::new(None),
    };
    let ControlFlow::Continue((opened, created)) = options
        .open_with_options_and_status(
            &fs,
            "dir/raced",
            &race_open,
            ResolveFlags::empty(),
            fs.link_resolver().as_mut(),
        )
        .unwrap();
    assert!(!created);
    let raced_loc = race_open.installed.lock().unwrap().clone().unwrap();
    assert!(opened.into_file().unwrap().location().ptr_eq(&raced_loc));
    assert!(dir.lookup_no_follow("raced").unwrap().ptr_eq(&raced_loc));

    let mut excl = options.clone();
    excl.create_new(true);
    let race_excl = RaceCreatePolicy {
        write_checks: Cell::new(0),
        name: "raced-excl",
        installed: Mutex::new(None),
    };
    assert!(matches!(
        excl.open_with_options_and_status(
            &fs,
            "dir/raced-excl",
            &race_excl,
            ResolveFlags::empty(),
            fs.link_resolver().as_mut(),
        ),
        Err(VfsError::AlreadyExists)
    ));

    // Guarded O_CREAT racing with a concurrent mkdir (even mode 0o555) must
    // return EISDIR rather than spurious EACCES or ENOENT.
    struct RaceDirPolicy {
        write_checks: Cell<usize>,
    }
    impl AccessPolicy for RaceDirPolicy {
        fn check_access(&self, loc: &Location, required: NodePermission) -> VfsResult<()> {
            if required.contains(NodePermission::OTHER_WRITE) {
                let n = self.write_checks.get() + 1;
                self.write_checks.set(n);
                if n <= 2 {
                    drop(loc.mountpoint().domain().write_namespace());
                } else if n == 3 {
                    loc.create(
                        "raced-dir",
                        CreateSpec::Directory,
                        CreateAttr::new(NodePermission::from_bits_truncate(0o555), 0, 0),
                    )
                    .unwrap();
                }
            }
            Ok(())
        }
        fn check_sticky_delete(&self, _: &Location, _: &Location) -> VfsResult<()> {
            Ok(())
        }
        fn check_hard_link(&self, _: &Location) -> VfsResult<()> {
            Ok(())
        }
    }
    let race_dir = RaceDirPolicy {
        write_checks: Cell::new(0),
    };
    assert!(matches!(
        options.open_with_options_and_status(
            &fs,
            "dir/raced-dir",
            &race_dir,
            ResolveFlags::empty(),
            fs.link_resolver().as_mut(),
        ),
        Err(VfsError::IsADirectory)
    ));

    // Guarded O_CREAT that observes an existing directory which is then
    // concurrently removed before admission must retry via SlotRace and create
    // the file rather than returning a spurious ENOENT.
    let doomed = dir
        .create("doomed-dir", CreateSpec::Directory, attr)
        .unwrap();
    let mut prepared_doomed = prepare(&fs, &options, "dir/doomed-dir");
    assert!(matches!(&prepared_doomed.target, WalkTarget::Existing(loc) if loc.ptr_eq(&doomed)));
    prepared_doomed.epoch = None;
    dir.unlink("doomed-dir", true).unwrap();
    assert!(matches!(
        options.admit(prepared_doomed, &AllowAllPolicy),
        Err(WalkError::Changed(
            crate::fs_core::walk::ChangeReason::SlotRace
        ))
    ));
}

#[test]
fn optimistic_and_guarded_admission_match_on_type_and_permission_errors() {
    let root = crate::test_memory::isolated_root();
    let dir_attr = CreateAttr::new(NodePermission::from_bits_truncate(0o555), 0, 0);
    let file_attr = CreateAttr::new(NodePermission::from_bits_truncate(0o000), 0, 0);
    root.create("rodir", CreateSpec::Directory, dir_attr)
        .unwrap();
    root.create("noaccess", CreateSpec::Regular, file_attr)
        .unwrap();
    let fs = FsContext::new(root).unwrap();

    struct ModePolicy {
        churn_epoch: bool,
        uid: u32,
    }
    impl AccessPolicy for ModePolicy {
        fn check_access(&self, loc: &Location, required: NodePermission) -> VfsResult<()> {
            if self.churn_epoch {
                drop(loc.mountpoint().domain().write_namespace());
            }
            credentials(self.uid, self.uid, &[]).check_access(loc, required)
        }
        fn check_sticky_delete(&self, _: &Location, _: &Location) -> VfsResult<()> {
            Ok(())
        }
        fn check_hard_link(&self, _: &Location) -> VfsResult<()> {
            Ok(())
        }
    }

    let mut creat_wronly = OpenOptions::new();
    creat_wronly.write(true).create(true).direct(true);
    let mut wronly = OpenOptions::new();
    wronly.write(true).direct(true);
    let mut rdonly_trunc = OpenOptions::new();
    rdonly_trunc.read(true).truncate(true).direct(true);
    let mut dir_only = OpenOptions::new();
    dir_only.read(true).directory(true).direct(true);
    let mut rdonly = OpenOptions::new();
    rdonly.read(true).direct(true);

    for (path, opts, expected) in [
        ("rodir", &creat_wronly, VfsError::IsADirectory),
        ("rodir", &wronly, VfsError::IsADirectory),
        ("rodir", &rdonly_trunc, VfsError::IsADirectory),
        ("noaccess", &dir_only, VfsError::NotADirectory),
        ("noaccess", &rdonly, VfsError::PermissionDenied),
    ] {
        let opt_err = opts
            .open_with_credentials(
                &fs,
                path,
                &ModePolicy {
                    churn_epoch: false,
                    uid: 1000,
                },
            )
            .err();
        let guarded_err = opts
            .open_with_credentials(
                &fs,
                path,
                &ModePolicy {
                    churn_epoch: true,
                    uid: 1000,
                },
            )
            .err();
        assert_eq!(opt_err, Some(expected), "optimistic {path}");
        assert_eq!(guarded_err, Some(expected), "guarded {path}");
    }
}

#[test]
fn missing_slot_race_on_readonly_or_unwritable_parent_admits_existing_entry() {
    let root = crate::test_memory::isolated_root();
    let dir_attr = CreateAttr::new(NodePermission::from_bits_truncate(0o555), 0, 0);
    let file_attr = CreateAttr::new(NodePermission::from_bits_truncate(0o644), 0, 0);
    let dir = root
        .create("unwritable", CreateSpec::Directory, dir_attr)
        .unwrap();
    let fs = FsContext::new(root.clone()).unwrap();

    let mut options = OpenOptions::new();
    options.read(true).create(true).direct(true);
    let mut prepared = prepare(&fs, &options, "unwritable/slot");
    // Simulate a guarded admission where the slot was created concurrently
    // after prepare observed Missing.
    prepared.epoch = None;
    let created = dir.create("slot", CreateSpec::Regular, file_attr).unwrap();

    // Non-owner has no WRITE on `dir`, yet opening the now-existing file with
    // O_CREAT|O_RDONLY must succeed rather than failing with EACCES.
    let unprivileged = credentials(2000, 2000, &[]);
    let ControlFlow::Continue(admitted) = options.admit(prepared, &unprivileged).unwrap();
    assert!(!admitted.newly_created);
    assert!(admitted.pin.location().ptr_eq(&created));

    // On a read-only mount, O_CREAT|O_RDONLY on a raced existing file still
    // succeeds, and O_CREAT|O_EXCL returns EEXIST instead of EROFS/EACCES.
    let ro_mount_at = root
        .create(
            "romnt",
            CreateSpec::Directory,
            CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0),
        )
        .unwrap();
    let ro_root = ro_mount_at
        .mount(&crate::test_memory::tmpfs_in(root.mountpoint().domain()))
        .unwrap()
        .root_location();
    let mut prepared_ro = prepare(&fs, &options, "romnt/slot");
    let mut prepared_excl = prepare(&fs, &options, "romnt/slot");
    assert!(matches!(prepared_ro.target, WalkTarget::Missing { .. }));
    assert!(matches!(prepared_excl.target, WalkTarget::Missing { .. }));
    prepared_ro.epoch = None;
    prepared_excl.epoch = None;
    let ro_file = ro_root
        .create("slot", CreateSpec::Regular, file_attr)
        .unwrap();
    ro_root.mountpoint().set_readonly(true).unwrap();

    let ControlFlow::Continue(admitted_ro) = options.admit(prepared_ro, &unprivileged).unwrap();
    assert!(!admitted_ro.newly_created);
    assert!(admitted_ro.pin.location().ptr_eq(&ro_file));

    let mut excl = options.clone();
    excl.create_new(true);
    assert!(matches!(
        excl.admit(prepared_excl, &unprivileged),
        Err(WalkError::Failure(VfsError::AlreadyExists))
    ));
}

#[test]
fn guarded_retries_are_bounded_and_unrecoverable_states_terminate_immediately() {
    use core::cell::Cell;

    let root = crate::test_memory::isolated_root();
    let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0);
    let dir = root.create("dir", CreateSpec::Directory, attr).unwrap();
    let fs = FsContext::new(root.clone()).unwrap();

    // Continuously force a same-slot symlink race in guarded mode:
    // - On each parent WRITE check for `dir/raced`, install a symlink `raced -> absent`.
    // - When re-walk follows `raced`, delete `raced` and resolve to `"raced"` so the
    //   next step observes Missing again and re-enters the race.
    // Bounded retries must terminate with WouldBlock instead of spinning forever.
    struct PerpetualSlotRacePolicy {
        write_checks: Cell<usize>,
    }
    impl AccessPolicy for PerpetualSlotRacePolicy {
        fn check_access(&self, loc: &Location, required: NodePermission) -> VfsResult<()> {
            if required.contains(NodePermission::OTHER_WRITE) {
                let n = self.write_checks.get() + 1;
                self.write_checks.set(n);
                if n <= 2 {
                    drop(loc.mountpoint().domain().write_namespace());
                } else {
                    loc.create(
                        "raced",
                        CreateSpec::Symlink { target: "absent" },
                        CreateAttr::new(NodePermission::from_bits_truncate(0o777), 0, 0),
                    )
                    .unwrap();
                }
            }
            Ok(())
        }
        fn check_sticky_delete(&self, _: &Location, _: &Location) -> VfsResult<()> {
            Ok(())
        }
        fn check_hard_link(&self, _: &Location) -> VfsResult<()> {
            Ok(())
        }
    }

    struct ClearOnFollowResolver {
        dir: Location,
        calls: usize,
    }
    impl LinkResolver for ClearOnFollowResolver {
        fn resolve_link(&mut self, _: &Location) -> VfsResult<crate::fs_core::walk::FollowTarget> {
            self.calls += 1;
            self.dir.unlink("raced", false).unwrap();
            Ok(crate::fs_core::walk::FollowTarget::Path("raced".into()))
        }
    }

    let mut options = OpenOptions::new();
    options.read(true).create(true).direct(true);
    let policy = PerpetualSlotRacePolicy {
        write_checks: Cell::new(0),
    };
    let mut resolver = ClearOnFollowResolver {
        dir: dir.clone(),
        calls: 0,
    };
    assert!(matches!(
        options.open_with_options(
            &fs,
            "dir/raced",
            &policy,
            ResolveFlags::empty(),
            &mut resolver
        ),
        Err(VfsError::WouldBlock)
    ));
    // 2 optimistic attempts + 8 bounded guarded attempts = 10 total write checks.
    assert_eq!(policy.write_checks.get(), 10);

    // Normal unmount must fail guarded resolution/mutation immediately with
    // NotFound, while lazy unmount keeps an already-held detached mount usable.
    let mnt_normal = root
        .create("mnt-normal", CreateSpec::Directory, attr)
        .unwrap();
    let normal_root = mnt_normal
        .mount(&crate::test_memory::tmpfs_in(root.mountpoint().domain()))
        .unwrap()
        .root_location();
    normal_root.create("f", CreateSpec::Regular, attr).unwrap();
    normal_root.unmount().unwrap();
    let unmounted_read = root.mountpoint().domain().read_namespace();
    assert_eq!(
        normal_root.validate_namespace_origin_in(unmounted_read.access()),
        Err(VfsError::NotFound)
    );
    drop(unmounted_read);
    let mut unmounted_write = root.mountpoint().domain().write_namespace();
    assert!(matches!(
        normal_root.create_checked_in(
            &mut unmounted_write,
            "new",
            CreateSpec::Regular,
            attr,
            &AllowAllPolicy
        ),
        Err(VfsError::NotFound)
    ));
    drop(unmounted_write);

    let mnt_lazy = root
        .create("mnt-lazy", CreateSpec::Directory, attr)
        .unwrap();
    let lazy_root = mnt_lazy
        .mount(&crate::test_memory::tmpfs_in(root.mountpoint().domain()))
        .unwrap()
        .root_location();
    let lazy_fs = FsContext::new(root)
        .unwrap()
        .with_current_dir(lazy_root.clone())
        .unwrap();
    lazy_root.detach_mount().unwrap();
    // Detached mount remains usable through an already-held FsContext.
    assert!(
        options
            .open_with_credentials(&lazy_fs, "lazy-file", &AllowAllPolicy)
            .is_ok()
    );
}

#[cfg(feature = "vfs")]
#[test]
fn resolve_cached_hits_warm_cache_and_rejects_blocking_or_mutating_paths() {
    use core::sync::atomic::{AtomicUsize, Ordering};

    use axfs_ng_vfs::SymlinkOps;

    let root = crate::test_memory::isolated_root();
    let domain = root.mountpoint().domain().clone();
    let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0);
    let scope = root.create("scope", CreateSpec::Directory, attr).unwrap();
    let sub = scope.create("sub", CreateSpec::Directory, attr).unwrap();
    let file = scope.create("file", CreateSpec::Regular, attr).unwrap();
    file.entry().as_file().unwrap().set_len(11).unwrap();
    let inner = sub.create("inner", CreateSpec::Regular, attr).unwrap();
    let secret = scope
        .create(
            "secret",
            CreateSpec::Regular,
            CreateAttr::new(NodePermission::from_bits_truncate(0o600), 0, 0),
        )
        .unwrap();
    scope
        .create("sym", CreateSpec::Symlink { target: "file" }, attr)
        .unwrap();
    let mnt_dir = scope.create("mnt", CreateSpec::Directory, attr).unwrap();
    let mounted = mnt_dir
        .mount(&crate::test_memory::tmpfs_in(&domain))
        .unwrap()
        .root_location();
    let mounted_file = mounted.create("mfile", CreateSpec::Regular, attr).unwrap();

    let fs = FsContext::new(root.clone())
        .unwrap()
        .with_current_dir(scope.clone())
        .unwrap();

    let mut read_opts = OpenOptions::new();
    read_opts.read(true).direct(true);
    let open = |opts: &OpenOptions, path, flags, policy: &dyn AccessPolicy| {
        opts.open_with_options(
            &fs,
            path,
            policy,
            flags,
            &mut DefaultLinkResolver as &mut dyn LinkResolver,
        )
    };

    // Cached hits across ordinary files, directories, symlinks, dotdot, and mounts.
    for (path, flags, expected) in [
        ("file", ResolveFlags::CACHED, &file),
        (
            "sub/inner",
            ResolveFlags::CACHED | ResolveFlags::BENEATH,
            &inner,
        ),
        ("sub/../file", ResolveFlags::CACHED, &file),
        (
            "/../file",
            ResolveFlags::CACHED | ResolveFlags::IN_ROOT,
            &file,
        ),
        (
            "sub/inner",
            ResolveFlags::CACHED | ResolveFlags::NO_XDEV,
            &inner,
        ),
        ("sym", ResolveFlags::CACHED, &file),
        ("mnt/mfile", ResolveFlags::CACHED, &mounted_file),
    ] {
        let ControlFlow::Continue(opened) = open(&read_opts, path, flags, &AllowAllPolicy).unwrap();
        assert!(
            opened.into_file().unwrap().location().ptr_eq(expected),
            "{path}"
        );
    }

    // Post-hit errors: scope, mount crossing, symlink policy, type, and DAC.
    assert!(matches!(
        open(
            &read_opts,
            "..",
            ResolveFlags::CACHED | ResolveFlags::BENEATH,
            &AllowAllPolicy
        ),
        Err(VfsError::CrossesDevices)
    ));
    assert!(matches!(
        open(
            &read_opts,
            "/scope/file",
            ResolveFlags::CACHED | ResolveFlags::BENEATH,
            &AllowAllPolicy
        ),
        Err(VfsError::CrossesDevices)
    ));
    assert!(matches!(
        open(
            &read_opts,
            "mnt/mfile",
            ResolveFlags::CACHED | ResolveFlags::NO_XDEV,
            &AllowAllPolicy
        ),
        Err(VfsError::CrossesDevices)
    ));
    assert!(matches!(
        open(
            &read_opts,
            "sym",
            ResolveFlags::CACHED | ResolveFlags::NO_SYMLINKS,
            &AllowAllPolicy
        ),
        Err(VfsError::FilesystemLoop)
    ));
    assert!(matches!(
        open(
            &read_opts,
            "secret",
            ResolveFlags::CACHED,
            &credentials(1000, 1000, &[])
        ),
        Err(VfsError::PermissionDenied)
    ));
    let _ = secret;
    let mut dir_opts = read_opts.clone();
    dir_opts.directory(true);
    assert!(matches!(
        open(&dir_opts, "file", ResolveFlags::CACHED, &AllowAllPolicy),
        Err(VfsError::NotADirectory)
    ));
    let mut write_opts = OpenOptions::new();
    write_opts.write(true).direct(true);
    assert!(matches!(
        open(&write_opts, "sub", ResolveFlags::CACHED, &AllowAllPolicy),
        Err(VfsError::IsADirectory)
    ));

    // Mutating opens fail immediately with WouldBlock and zero side effects.
    let mut create_opts = read_opts.clone();
    create_opts.create(true);
    assert!(matches!(
        open(
            &create_opts,
            "never-created",
            ResolveFlags::CACHED,
            &AllowAllPolicy
        ),
        Err(VfsError::WouldBlock)
    ));
    assert!(matches!(
        scope.lookup_no_follow("never-created"),
        Err(VfsError::NotFound)
    ));
    let mut trunc_opts = OpenOptions::new();
    trunc_opts
        .read(true)
        .write(true)
        .truncate(true)
        .direct(true);
    assert!(matches!(
        open(&trunc_opts, "file", ResolveFlags::CACHED, &AllowAllPolicy),
        Err(VfsError::WouldBlock)
    ));
    assert_eq!(file.metadata().unwrap().size, 11);

    // Magic links never invoke resolve_link under CACHED.
    struct CountingMagic(AtomicUsize);
    impl LinkResolver for CountingMagic {
        fn is_magic_link(&self, _: &Location) -> bool {
            true
        }
        fn resolve_link(&mut self, _: &Location) -> VfsResult<crate::fs_core::walk::FollowTarget> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(crate::fs_core::walk::FollowTarget::Path("file".into()))
        }
    }
    let mut magic = CountingMagic(AtomicUsize::new(0));
    assert!(matches!(
        read_opts.open_with_options(
            &fs,
            "sym",
            &AllowAllPolicy,
            ResolveFlags::CACHED,
            &mut magic
        ),
        Err(VfsError::WouldBlock)
    ));
    assert!(matches!(
        read_opts.open_with_options(
            &fs,
            "sym",
            &AllowAllPolicy,
            ResolveFlags::CACHED | ResolveFlags::NO_MAGICLINKS,
            &mut magic,
        ),
        Err(VfsError::FilesystemLoop)
    ));
    assert_eq!(magic.0.load(Ordering::Relaxed), 0);

    // A slow symlink whose SymlinkOps leaves read_link_cached() as None returns
    // WouldBlock without invoking read_link().
    struct SlowSymlink {
        fs: Arc<SimpleFs>,
        reads: Arc<AtomicUsize>,
    }
    impl NodeOps for SlowSymlink {
        fn inode(&self) -> u64 {
            42
        }
        fn metadata(&self) -> VfsResult<Metadata> {
            Ok(Metadata {
                device: 0,
                inode: 42,
                nlink: 1,
                mode: NodePermission::from_bits_truncate(0o777),
                node_type: NodeType::Symlink,
                uid: 0,
                gid: 0,
                size: 4,
                block_size: 4096,
                blocks: 0,
                rdev: axfs_ng_vfs::DeviceId::default(),
                atime: axfs_ng_vfs::FileTime::ZERO,
                mtime: axfs_ng_vfs::FileTime::ZERO,
                ctime: axfs_ng_vfs::FileTime::ZERO,
            })
        }
        fn update_metadata(&self, _: MetadataUpdate) -> VfsResult<()> {
            Ok(())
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
    impl SymlinkOps for SlowSymlink {
        fn read_link(&self) -> VfsResult<String> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            Ok(String::from("target"))
        }
    }
    let slow_reads = Arc::new(AtomicUsize::new(0));
    let slow_fs = SimpleFs::new_with(&VfsDomain::new(), String::from("slow-sym"), 0, |fs| {
        let mut schema = axfs_ng_vfs::tree::DirSchema::new();
        let slow: Arc<dyn SymlinkOps> = Arc::new(SlowSymlink {
            fs: fs.clone(),
            reads: slow_reads.clone(),
        });
        schema.add("slow", axfs_ng_vfs::tree::NodeOpsMux::Symlink(slow));
        axfs_ng_vfs::tree::SimpleDir::new_maker(fs, Arc::new(schema))
    });
    let slow_root = Mountpoint::new_root(&slow_fs).root_location();
    let _ = slow_root.lookup_no_follow("slow").unwrap();
    let slow_ctx = FsContext::new(slow_root).unwrap();
    assert!(matches!(
        read_opts.open_with_options(
            &slow_ctx,
            "slow",
            &AllowAllPolicy,
            ResolveFlags::CACHED,
            &mut DefaultLinkResolver as &mut dyn LinkResolver,
        ),
        Err(VfsError::WouldBlock)
    ));
    assert_eq!(slow_reads.load(Ordering::Relaxed), 0);

    // Stale epoch between cached prepare and admit returns EpochChanged without blocking.
    let prepared = read_opts
        .prepare_open_in_mode(
            &fs,
            Path::new("file"),
            &AllowAllPolicy,
            ResolveFlags::CACHED,
            &mut DefaultLinkResolver as &mut dyn LinkResolver,
            crate::fs_core::walk::WalkMode::Cached,
        )
        .unwrap();
    drop(domain.write_namespace());
    assert!(matches!(
        read_opts.admit(prepared, &AllowAllPolicy),
        Err(WalkError::Changed(
            crate::fs_core::walk::ChangeReason::EpochChanged
        ))
    ));

    // Holding the namespace write lock on the same thread proves CACHED never
    // blocks on namespace locks or falls back to Guarded mode.
    {
        let _write = domain.write_namespace();
        assert!(matches!(
            open(&read_opts, "file", ResolveFlags::CACHED, &AllowAllPolicy),
            Err(VfsError::WouldBlock)
        ));
        assert!(matches!(
            fs.resolve_with_options(
                "sub/../file",
                ResolveFlags::CACHED,
                &mut DefaultLinkResolver
            ),
            Err(VfsError::WouldBlock)
        ));
    }
}

#[cfg(feature = "vfs")]
#[test]
fn resolve_cached_never_invokes_backend_on_cold_miss_or_non_permanent_dirs() {
    use core::sync::atomic::{AtomicUsize, Ordering};

    use axfs_ng_vfs::{
        NamespaceLookupPolicy, NativeNameResolver, RegularFileOps, path::ValidatedName,
    };

    struct DummyFile {
        node: SimpleFsNode,
    }
    impl NodeOps for DummyFile {
        fn inode(&self) -> u64 {
            self.node.inode()
        }
        fn metadata(&self) -> VfsResult<Metadata> {
            self.node.metadata()
        }
        fn update_metadata(&self, u: MetadataUpdate) -> VfsResult<()> {
            self.node.update_metadata(u)
        }
        fn filesystem(&self) -> &dyn FilesystemOps {
            self.node.filesystem()
        }
        fn sync(&self, _: bool) -> VfsResult<()> {
            Ok(())
        }
        fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
            self
        }
    }
    impl RegularFileOps for DummyFile {
        fn read_at(&self, _: &mut [u8], _: u64) -> VfsResult<usize> {
            Ok(0)
        }
        fn write_at(&self, _: &[u8], _: u64) -> VfsResult<usize> {
            Ok(0)
        }
        fn append(&self, _: &[u8]) -> VfsResult<(usize, u64)> {
            Ok((0, 0))
        }
        fn set_len(&self, _: u64) -> VfsResult<()> {
            Ok(())
        }
    }

    struct FoldResolver;
    impl NativeNameResolver for FoldResolver {
        fn name_key(&self, _: NamespaceAccess<'_>, name: ValidatedName<'_>) -> VfsResult<NameKey> {
            let lower = name.as_str().to_ascii_lowercase();
            Ok(NameKey::exact(ValidatedName::parse(&lower)?))
        }
    }

    struct CountingDir {
        fs: Arc<SimpleFs>,
        node: SimpleFsNode,
        policy: NamespaceLookupPolicy,
        fold: bool,
        prepare_calls: Arc<AtomicUsize>,
        lookup_calls: Arc<AtomicUsize>,
        this: WeakDirEntry,
    }
    impl NodeOps for CountingDir {
        fn inode(&self) -> u64 {
            self.node.inode()
        }
        fn metadata(&self) -> VfsResult<Metadata> {
            self.node.metadata()
        }
        fn update_metadata(&self, u: MetadataUpdate) -> VfsResult<()> {
            self.node.update_metadata(u)
        }
        fn filesystem(&self) -> &dyn FilesystemOps {
            self.node.filesystem()
        }
        fn sync(&self, _: bool) -> VfsResult<()> {
            Ok(())
        }
        fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
            self
        }
    }
    impl DirNodeOps for CountingDir {
        fn read_dir(&self, _: DirectoryCursor, _: &mut dyn DirEntrySink) -> VfsResult<usize> {
            Ok(0)
        }
        fn namespace_lookup_policy(&self, _: &str) -> NamespaceLookupPolicy {
            self.policy
        }
        fn prepare_namespace_lookup(&self, _: ValidatedName<'_>) -> VfsResult<()> {
            self.prepare_calls.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        fn name_resolver(&self) -> Option<&dyn NativeNameResolver> {
            static FOLD: FoldResolver = FoldResolver;
            self.fold.then_some(&FOLD as &dyn NativeNameResolver)
        }
        fn lookup_in(&self, _: NamespaceAccess<'_>, key: &NameKey) -> VfsResult<DirEntry> {
            self.lookup_calls.fetch_add(1, Ordering::Relaxed);
            if key.as_str() != "cold" {
                return Err(VfsError::NotFound);
            }
            let file = Arc::new(DummyFile {
                node: SimpleFsNode::new(
                    self.fs.clone(),
                    NodeType::RegularFile,
                    NodePermission::from_bits_truncate(0o644),
                ),
            });
            Ok(DirEntry::new_file(
                FileNode::new(file),
                Reference::new(self.this.upgrade(), String::from("cold")),
            ))
        }
    }

    let make_fs = |policy, fold| {
        let prepare_calls = Arc::new(AtomicUsize::new(0));
        let lookup_calls = Arc::new(AtomicUsize::new(0));
        let fs = SimpleFs::new_with(&VfsDomain::new(), String::from("counting-cached"), 0, {
            let prepare_calls = prepare_calls.clone();
            let lookup_calls = lookup_calls.clone();
            move |fs| {
                Arc::new(move |this| {
                    Arc::new(CountingDir {
                        fs: fs.clone(),
                        node: SimpleFsNode::new(
                            fs.clone(),
                            NodeType::Directory,
                            NodePermission::from_bits_truncate(0o755),
                        ),
                        policy,
                        fold,
                        prepare_calls: prepare_calls.clone(),
                        lookup_calls: lookup_calls.clone(),
                        this,
                    })
                })
            }
        });
        let root = Mountpoint::new_root(&fs).root_location();
        (root, prepare_calls, lookup_calls)
    };

    let mut opts = OpenOptions::new();
    opts.read(true).direct(true);

    // 1. Permanent exact-name directory: cold miss does not touch backend;
    //    warm hit does not touch backend; after cache clear it misses again.
    let (root, prepares, lookups) = make_fs(NamespaceLookupPolicy::Permanent, false);
    let ctx = FsContext::new(root.clone()).unwrap();
    assert!(matches!(
        opts.open_with_options(
            &ctx,
            "cold",
            &AllowAllPolicy,
            ResolveFlags::CACHED,
            &mut DefaultLinkResolver as &mut dyn LinkResolver,
        ),
        Err(VfsError::WouldBlock)
    ));
    assert_eq!(
        (
            prepares.load(Ordering::Relaxed),
            lookups.load(Ordering::Relaxed)
        ),
        (0, 0)
    );

    let ControlFlow::Continue(_) = opts
        .open_with_options(
            &ctx,
            "cold",
            &AllowAllPolicy,
            ResolveFlags::empty(),
            &mut DefaultLinkResolver as &mut dyn LinkResolver,
        )
        .unwrap();
    let warmed = (
        prepares.load(Ordering::Relaxed),
        lookups.load(Ordering::Relaxed),
    );
    assert!(warmed.1 >= 1);

    let ControlFlow::Continue(_) = opts
        .open_with_options(
            &ctx,
            "cold",
            &AllowAllPolicy,
            ResolveFlags::CACHED,
            &mut DefaultLinkResolver as &mut dyn LinkResolver,
        )
        .unwrap();
    assert_eq!(
        (
            prepares.load(Ordering::Relaxed),
            lookups.load(Ordering::Relaxed)
        ),
        warmed
    );

    root.entry().as_dir().unwrap().clear_cached_entries();
    assert!(matches!(
        opts.open_with_options(
            &ctx,
            "cold",
            &AllowAllPolicy,
            ResolveFlags::CACHED,
            &mut DefaultLinkResolver as &mut dyn LinkResolver,
        ),
        Err(VfsError::WouldBlock)
    ));
    assert_eq!(
        (
            prepares.load(Ordering::Relaxed),
            lookups.load(Ordering::Relaxed)
        ),
        warmed
    );

    // 2. Ephemeral, Revalidate, and case-folding (NativeNameResolver) dirs
    //    always fail CACHED with WouldBlock and never invoke backend lookup.
    for (policy, fold) in [
        (NamespaceLookupPolicy::Ephemeral, false),
        (NamespaceLookupPolicy::Revalidate, false),
        (NamespaceLookupPolicy::Permanent, true),
    ] {
        let (root, prepares, lookups) = make_fs(policy, fold);
        let ctx = FsContext::new(root).unwrap();
        let _ = ctx.resolve("cold");
        let after_warm = (
            prepares.load(Ordering::Relaxed),
            lookups.load(Ordering::Relaxed),
        );
        assert!(matches!(
            opts.open_with_options(
                &ctx,
                "cold",
                &AllowAllPolicy,
                ResolveFlags::CACHED,
                &mut DefaultLinkResolver as &mut dyn LinkResolver,
            ),
            Err(VfsError::WouldBlock)
        ));
        assert_eq!(
            (
                prepares.load(Ordering::Relaxed),
                lookups.load(Ordering::Relaxed)
            ),
            after_warm
        );
    }
}
