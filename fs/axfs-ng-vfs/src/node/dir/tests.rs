//! Deterministic backend interleavings exercise the actual DirNode cache.

use alloc::{boxed::Box, string::String, sync::Arc};
use core::{
    any::Any,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use hashbrown::HashMap;

use super::*;
use crate::{
    AccessPolicy, AllowAllPolicy, FileNode, Filesystem, FilesystemOps, Location, Metadata,
    MetadataUpdate, MountFlags, MountNamespace, Mountpoint, NamespaceAccess, NamespaceWrite,
    Reference, StatFs, TerminalSlotError, VfsDomain,
    tree::{DirSchema, SimpleDir, SimpleFile, SimpleFs},
};

#[test]
fn missing_names_are_cached_without_evicting_positive_owners() {
    let (directory, backend) = fixture();
    let child = create_directory(&directory, "present");
    child.user_data().insert(42_u32);
    assert_missing(&directory, "missing");
    let before = backend.lookups.load(Ordering::Relaxed);
    assert_missing(&directory, "missing");
    assert_eq!(backend.lookups.load(Ordering::Relaxed), before);

    for index in 0..1024 {
        assert_missing(&directory, &alloc::format!("missing-{index}"));
    }
    let before = backend.lookups.load(Ordering::Relaxed);
    assert_missing(&directory, "missing");
    assert_eq!(backend.lookups.load(Ordering::Relaxed), before + 1);
    let cached = directory.lookup("present").unwrap();
    assert!(cached.ptr_eq(&child));
    assert_eq!(*cached.user_data().get::<u32>().unwrap(), 42);
}

#[test]
fn non_not_found_errors_are_never_cached() {
    let (directory, backend) = fixture();
    for error in [
        VfsError::Io,
        VfsError::PermissionDenied,
        VfsError::InvalidData,
    ] {
        *backend.lookup_error.lock() = error;
        let before = backend.lookups.load(Ordering::Relaxed);
        for _ in 0..2 {
            assert!(matches!(directory.lookup("missing"), Err(actual) if actual == error));
        }
        assert_eq!(backend.lookups.load(Ordering::Relaxed), before + 2);
    }
}

#[test]
fn opted_out_and_uncacheable_directories_revalidate_missing_names() {
    for policy in [CachePolicy::PositiveOnly, CachePolicy::Disabled] {
        let backend = Arc::new(ScriptedDirectory {
            policy,
            ..Default::default()
        });
        let directory = DirNode::new(backend.clone());
        assert_missing(&directory, "missing");
        assert_missing(&directory, "missing");
        assert_eq!(backend.lookups.load(Ordering::Relaxed), 2);
    }
}

#[test]
fn mixed_directory_revalidates_only_dynamic_children() {
    let backend = Arc::new(ScriptedDirectory {
        policy: CachePolicy::Mixed,
        ..Default::default()
    });
    let directory = DirNode::new(backend.clone());
    let stable = create_directory(&directory, "stable");
    create_directory(&directory, "volatile");

    assert!(directory.lookup("stable").unwrap().ptr_eq(&stable));
    assert!(directory.lookup("stable").unwrap().ptr_eq(&stable));
    assert_eq!(backend.lookups.load(Ordering::Relaxed), 0);

    assert!(directory.lookup_cache("volatile").is_none());
    directory.lookup("volatile").unwrap();
    directory.lookup("volatile").unwrap();
    assert_missing(&directory, "volatile-missing");
    assert_missing(&directory, "volatile-missing");
    assert_eq!(backend.lookups.load(Ordering::Relaxed), 4);
}

#[test]
fn stale_missing_lookup_cannot_hide_a_completed_create() {
    let (directory, backend) = fixture();
    let changed = directory.clone();
    *backend.after_lookup.lock() = Some(Box::new(move || {
        create_directory(&changed, "created");
    }));
    assert_missing(&directory, "created");
    assert!(directory.lookup("created").is_ok());
}

#[test]
fn cache_clear_rejects_an_in_flight_positive_lookup() {
    let (directory, backend) = fixture();
    let child = create_directory(&directory, "present");
    directory.clear_cached_entries();
    let changed = directory.clone();
    *backend.after_lookup.lock() = Some(Box::new(move || changed.clear_cached_entries()));
    assert!(directory.lookup("present").unwrap().ptr_eq(&child));
    assert!(directory.lookup_cache("present").is_none());
}

#[test]
fn cache_clear_rejects_an_in_flight_missing_lookup() {
    let (directory, backend) = fixture();
    let changed = directory.clone();
    *backend.after_lookup.lock() = Some(Box::new(move || changed.clear_cached_entries()));
    assert_missing(&directory, "missing");
    assert_missing(&directory, "missing");
    assert_eq!(backend.lookups.load(Ordering::Relaxed), 2);
}

#[test]
fn failed_mutation_invalidates_missing_results_without_losing_positive_owners() {
    let (directory, backend) = fixture();
    let preserved = create_directory(&directory, "preserved");
    assert_missing(&directory, "created");
    backend.fail_after_create.store(true, Ordering::Relaxed);
    assert!(matches!(
        directory.create(
            "created",
            CreateSpec::Directory,
            CreateAttr::new(NodePermission::default(), 0, 0)
        ),
        Err(VfsError::Io)
    ));
    assert!(directory.lookup("created").is_ok());
    assert!(directory.lookup("preserved").unwrap().ptr_eq(&preserved));
}

#[test]
fn successful_create_replaces_a_cached_missing_name() {
    let (directory, _) = fixture();
    assert_missing(&directory, "created");
    let child = create_directory(&directory, "created");
    assert!(directory.lookup("created").unwrap().ptr_eq(&child));
}

#[test]
fn a_second_directory_alias_invalidates_cached_missing_names() {
    let (directory, backend) = fixture();
    let alias = DirNode::new(backend);
    assert_missing(&directory, "created");
    let child = create_directory(&alias, "created");
    assert!(directory.lookup("created").unwrap().ptr_eq(&child));
}

#[test]
fn unavailable_generation_forces_authoritative_lookup() {
    let (directory, backend) = fixture();
    assert_missing(&directory, "missing");
    *backend.generation.lock() = Ok(None);
    let before = backend.lookups.load(Ordering::Relaxed);
    assert_missing(&directory, "missing");
    assert_missing(&directory, "missing");
    assert_eq!(backend.lookups.load(Ordering::Relaxed), before + 2);
    *backend.generation.lock() = Err(VfsError::Io);
    assert!(matches!(directory.lookup("missing"), Err(VfsError::Io)));
}

#[test]
fn an_alias_mutation_during_lookup_prevents_negative_publication() {
    let (directory, backend) = fixture();
    let alias = DirNode::new(backend.clone());
    *backend.after_lookup.lock() = Some(Box::new(move || {
        create_directory(&alias, "created");
    }));
    assert_missing(&directory, "created");
    assert!(directory.lookup("created").is_ok());
}

#[test]
fn terminal_capability_does_not_follow_backend_errno() {
    let domain = VfsDomain::new();
    let unordered = SimpleFs::new_with(&domain, "unordered".into(), 0, |fs| {
        SimpleDir::new_maker(fs, Arc::new(DirSchema::new()))
    });
    let root = Mountpoint::new_root(&unordered).root_location();
    let ns = MountNamespace::from_location(&root);
    let attr = CreateAttr::new(NodePermission::default(), 0, 0);
    assert_eq!(
        ns.terminal_observation(&root, "missing", None)
            .unwrap()
            .create_missing(attr, &AllowAllPolicy)
            .unwrap_err(),
        TerminalSlotError::Unsupported,
    );
    assert!(matches!(
        root.lookup_no_follow("missing"),
        Err(VfsError::NotFound)
    ));

    let completion = Arc::new(RawSpinLock::new(None));
    let fs = ordered_filesystem(&domain, completion.clone());
    let root = Mountpoint::new_root(&fs).root_location();
    let ns = MountNamespace::from_location(&root);
    let backend = root.entry().downcast::<ScriptedDirectory>().unwrap();
    let create = |name| {
        ns.terminal_observation(&root, name, None)
            .unwrap()
            .create_missing(attr, &AllowAllPolicy)
    };
    let unsupported = VfsError::OperationNotSupported;
    *backend.lookup_error.lock() = unsupported;
    assert_eq!(
        create("lookup-fails").unwrap_err(),
        TerminalSlotError::Rejected(unsupported)
    );
    *backend.lookup_error.lock() = VfsError::NotFound;
    *backend.create_error.lock() = Some(unsupported);
    assert_eq!(
        create("create-fails").unwrap_err(),
        TerminalSlotError::Rejected(unsupported)
    );
    assert_missing(root.entry().as_dir().unwrap(), "lookup-fails");
    assert_missing(root.entry().as_dir().unwrap(), "create-fails");

    *backend.create_error.lock() = None;
    *completion.lock() = Some(Box::new(move || Err(unsupported)));
    assert_eq!(
        create("installed").unwrap_err(),
        TerminalSlotError::Committed(unsupported)
    );
    assert!(root.lookup_no_follow("installed").is_ok());
}

// Errors with the same errno must not select a different publication/fallback
// path. The backend records the real namespace independently of cache state.
#[test]
fn regular_create_effects_control_publication_not_errno() {
    let domain = VfsDomain::new();
    let completion = Arc::new(RawSpinLock::new(None));
    let fs = ordered_filesystem(&domain, completion.clone());
    let root = Mountpoint::new_root(&fs).root_location();
    let ns = MountNamespace::from_location(&root);
    let backend = root.entry().downcast::<ScriptedDirectory>().unwrap();
    let directory = root.entry().as_dir().unwrap();
    let attr = CreateAttr::new(NodePermission::default(), 0, 0);
    for (mode, name, expected) in [
        (
            1,
            "without-entry",
            TerminalSlotError::Committed(VfsError::Io),
        ),
        (
            2,
            "uncertain",
            TerminalSlotError::Indeterminate(VfsError::AlreadyExists),
        ),
    ] {
        backend.create_effect.store(mode, Ordering::Relaxed);
        assert_eq!(
            ns.terminal_observation(&root, name, None)
                .unwrap()
                .create_missing(attr, &AllowAllPolicy)
                .unwrap_err(),
            expected,
        );
        assert!(directory.lookup_cache(name).is_none());
        let actual = backend.entries.lock().get(name).unwrap().clone();
        assert!(actual.is_linked_at(root.entry(), name));
        assert!(root.lookup_no_follow(name).unwrap().entry().ptr_eq(&actual));
    }
    backend.create_effect.store(0, Ordering::Relaxed);
    // Ordinary open must not mistake a post-install AlreadyExists completion
    // error for a proven pre-create collision and silently reopen the name.
    *completion.lock() = Some(Box::new(|| Err(VfsError::AlreadyExists)));
    let before = backend.lookups.load(Ordering::Relaxed);
    let options = OpenOptions {
        create: true,
        ..Default::default()
    };
    assert!(matches!(
        directory.open_file("completion", &options),
        Err(VfsError::AlreadyExists)
    ));
    assert_eq!(backend.lookups.load(Ordering::Relaxed), before + 1);
    let cached = directory.lookup_cache("completion").unwrap();
    assert!(cached.ptr_eq(backend.entries.lock().get("completion").unwrap()));
}

#[test]
fn terminal_create_arbitrates_readonly_publication_through_completion() {
    let domain = VfsDomain::new();
    let anchor_fs = SimpleFs::new_with(&domain, "anchor".into(), 0, |fs| {
        SimpleDir::new_maker(fs, Arc::new(DirSchema::new()))
    });
    let before_completion = Arc::new(RawSpinLock::new(None));
    let filesystem = ordered_filesystem(&domain, before_completion.clone());
    let anchor = Mountpoint::new_root(&anchor_fs).root_location();
    let root = anchor.mount(&filesystem).unwrap().root_location();
    let alias_anchor = Mountpoint::new_root(&anchor_fs).root_location();
    let alias = alias_anchor.mount(&filesystem).unwrap().root_location();
    let ns = MountNamespace::from_location(&root);
    let attr = CreateAttr::new(NodePermission::default(), 0, 0);
    let observe = |name| ns.terminal_observation(&root, name, None).unwrap();

    *before_completion.lock() = Some(Box::new({
        let root = root.clone();
        let alias = alias.clone();
        let filesystem = filesystem.clone();
        move || {
            assert_eq!(root.detach_mount(), Err(VfsError::ResourceBusy));
            assert_eq!(
                alias.mountpoint().set_filesystem_readonly(true),
                Err(VfsError::ResourceBusy),
            );
            assert_eq!(filesystem.set_readonly(true), Err(VfsError::ResourceBusy));
            assert_eq!(
                root.mountpoint().update_mount_options(|options| {
                    options.flags.insert(MountFlags::READ_ONLY);
                }),
                Err(VfsError::ResourceBusy),
            );
            let before = alias.mountpoint().mount_options();
            assert_eq!(
                alias.mountpoint().remount_filesystem(true, |options| {
                    options.flags.insert(MountFlags::NO_EXEC);
                }),
                Err(VfsError::ResourceBusy),
            );
            assert_eq!(alias.mountpoint().mount_options(), before);
            assert!(
                !root.is_readonly(),
                "shared readonly changed before create returned"
            );

            // Local changes to an idle alias, repeats, and unrelated flags
            // on the writing mount do not conflict with this reservation.
            alias.mountpoint().set_readonly(true).unwrap();
            alias.mountpoint().set_readonly(true).unwrap();
            alias.mountpoint().set_readonly(false).unwrap();
            root.mountpoint()
                .update_mount_options(|options| options.flags.insert(MountFlags::NO_EXEC))
                .unwrap();
            Err(VfsError::Io)
        }
    }));
    assert_eq!(
        observe("committed")
            .create_missing(attr, &AllowAllPolicy)
            .unwrap_err(),
        TerminalSlotError::Committed(VfsError::Io),
    );
    assert!(!root.lookup_no_follow("committed").unwrap().is_dir());

    alias.mountpoint().remount_filesystem(true, |_| {}).unwrap();
    assert!(root.is_readonly());
    assert!(alias.mountpoint().is_readonly());
    assert_eq!(
        observe("rejected")
            .create_missing(attr, &AllowAllPolicy)
            .unwrap_err(),
        TerminalSlotError::Rejected(VfsError::ReadOnlyFilesystem),
    );
    assert!(matches!(
        root.lookup_no_follow("rejected"),
        Err(VfsError::NotFound)
    ));
    alias
        .mountpoint()
        .remount_filesystem(false, |_| {})
        .unwrap();
    let created = observe("rejected")
        .create_missing(attr, &AllowAllPolicy)
        .unwrap();
    assert!(root.lookup_no_follow("rejected").unwrap().ptr_eq(&created));
    root.detach_mount().unwrap();
}

#[test]
fn fresh_attachment_and_terminal_admission_exclude_each_other_before_backend_preparation() {
    let domain = VfsDomain::new();
    let filesystem = ordered_filesystem(&domain, Arc::new(RawSpinLock::new(None)));
    let root = Mountpoint::new_root(&filesystem).root_location();
    let namespace = MountNamespace::from_location(&root);
    let attr = CreateAttr::new(NodePermission::default(), 0, 0);
    let file = root.create("file", CreateSpec::Regular, attr).unwrap();
    let backend = Arc::new(AttachmentBackend {
        filesystem: filesystem.clone(),
        on_root: Box::new({
            let namespace = namespace.clone();
            let root = root.clone();
            move || {
                let created = namespace
                    .terminal_observation(&root, "too-late", None)
                    .unwrap()
                    .create_missing(
                        attr,
                        &CheckParent(|| panic!("attachment reserves the root")),
                    );
                assert_eq!(
                    created.unwrap_err(),
                    TerminalSlotError::Rejected(VfsError::ResourceBusy)
                );
                assert!(matches!(
                    root.lookup_no_follow("too-late"),
                    Err(VfsError::NotFound)
                ));
                assert!(!root.is_mountpoint());
            }
        }),
        preparations: AtomicUsize::new(0),
    });
    let incoming = Filesystem::new(&domain, backend.clone());
    let policy = CheckParent(|| {
        assert_eq!(root.mount(&incoming).unwrap_err(), VfsError::ResourceBusy);
        assert_eq!(backend.preparations.load(Ordering::Relaxed), 0);
    });
    namespace
        .terminal_observation(&root, "file", Some(&file))
        .unwrap()
        .pin_existing(&policy)
        .unwrap();
    let mounted = root.mount(&incoming).unwrap();
    assert!(
        root.clone()
            .resolve_mountpoint()
            .ptr_eq(&mounted.root_location())
    );
    assert_eq!(backend.preparations.load(Ordering::Relaxed), 1);
}

#[test]
fn domain_writer_publishes_committed_rename_and_quarantines_uncertain_removal() {
    struct ProtectEntry<'a>(&'a DirEntry);
    impl AccessPolicy for ProtectEntry<'_> {
        fn check_access(&self, _: &Location, _: NodePermission) -> VfsResult {
            Ok(())
        }

        fn check_sticky_delete(&self, _: &Location, entry: &Location) -> VfsResult {
            if entry.entry().ptr_eq(self.0) {
                Err(VfsError::OperationNotPermitted)
            } else {
                Ok(())
            }
        }

        fn check_hard_link(&self, _: &Location) -> VfsResult {
            Ok(())
        }
    }

    let domain = VfsDomain::new();
    let fs = scripted_transaction_fs(&domain);
    let root = Mountpoint::new_root(&fs).root_location();
    let attr = CreateAttr::new(NodePermission::default(), 0, 0);
    let source = root.create("before", CreateSpec::Regular, attr).unwrap();
    let replaced = root.create("after", CreateSpec::Regular, attr).unwrap();
    source.user_data().insert(42_u32);
    let uncertain = root
        .create("uncertain", CreateSpec::Directory, attr)
        .unwrap();
    let held = uncertain
        .create("held", CreateSpec::Directory, attr)
        .unwrap();
    let leaf = held.create("leaf", CreateSpec::Regular, attr).unwrap();
    let mount = held.mount(&scripted_transaction_fs(&domain)).unwrap();
    let mounted_root = mount.root_location();
    let dir = root.entry().as_dir().unwrap();
    let backend = dir.downcast::<ScriptedDirectory>().unwrap();
    let before = backend.lookups.load(Ordering::Relaxed);

    let mut txn = domain.write_namespace();
    assert!(matches!(
        root.rename_checked_in(
            &mut txn,
            "before",
            (&root, "after"),
            RenameOptions::REPLACE,
            &ProtectEntry(replaced.entry()),
        ),
        Err(VfsError::OperationNotPermitted)
    ));
    for (name, original) in [("before", &source), ("after", &replaced)] {
        assert!(
            root.lookup_no_follow_in(txn.access(), name)
                .unwrap()
                .ptr_eq(original)
        );
    }
    let moved = root
        .rename_in(&mut txn, "before", &root, "after", RenameOptions::REPLACE)
        .unwrap();
    assert_eq!(moved.status, Err(VfsError::StorageFull));
    assert!(matches!(moved.effect.source, SlotAfter::Absent));
    assert!(matches!(moved.effect.target, SlotAfter::Source));
    assert_eq!(
        backend.lookups.load(Ordering::Relaxed),
        before,
        "do not rediscover identity"
    );
    assert!(
        matches!(source.entry().position(), crate::DentryPosition::Linked { name, .. } if name.as_ref() == "after")
    );
    assert!(!replaced.entry().is_linked());
    assert!(matches!(
        root.lookup_no_follow_in(txn.access(), "before"),
        Err(VfsError::NotFound)
    ));
    dir.clear_cached_entries();
    assert!(
        root.lookup_no_follow_in(txn.access(), "after")
            .unwrap()
            .ptr_eq(&source)
    );
    let removed = root.unlink_in(&mut txn, "after", false);
    assert!(matches!(removed.effect, RemoveEffect::Indeterminate));
    assert_eq!(removed.status, Err(VfsError::Io));
    held.validate_namespace_origin_in(txn.access()).unwrap();
    mounted_root
        .validate_namespace_origin_in(txn.access())
        .unwrap();
    let removed = root.unlink_in(&mut txn, "uncertain", true);
    assert!(matches!(removed.effect, RemoveEffect::Indeterminate));
    assert_eq!(removed.status, Err(VfsError::Io));

    // Deliberately probe the component primitive without authorizing `held`
    // as a starting point. It can still see a local child, but neither
    // the origin proof nor final mutation may authorize that ancestry.
    assert!(
        held.lookup_no_follow_in(txn.access(), "leaf")
            .unwrap()
            .ptr_eq(&leaf)
    );
    assert_eq!(
        held.validate_namespace_origin_in(txn.access()),
        Err(VfsError::Io)
    );
    assert_eq!(
        mounted_root.validate_namespace_origin_in(txn.access()),
        Err(VfsError::Io)
    );
    for parent in [&held, &mounted_root] {
        let denied = parent.create_in(&mut txn, "not-created", CreateSpec::Regular, attr);
        assert!(matches!(denied.effect, InstallEffect::Unchanged));
        assert_eq!(denied.status, Err(VfsError::Io));
    }
    drop(txn);

    dir.clear_cached_entries();
    assert!(matches!(
        source.entry().position(),
        crate::DentryPosition::Indeterminate { .. }
    ));
    assert_eq!(source.absolute_path(), Err(VfsError::Io));
    assert!(matches!(root.lookup_no_follow("after"), Err(VfsError::Io)));
    assert!(matches!(
        root.create("after", CreateSpec::Regular, attr),
        Err(VfsError::Io)
    ));
    assert_eq!(*source.user_data().get::<u32>().unwrap(), 42);
    assert!(matches!(held.lookup_no_follow("leaf"), Err(VfsError::Io)));
    assert!(matches!(
        held.entry().as_dir().unwrap().lookup("leaf"),
        Err(VfsError::Io)
    ));
    assert!(matches!(
        mounted_root.lookup_no_follow("leaf"),
        Err(VfsError::Io)
    ));
    mounted_root.detach_mount().unwrap();
    for location in [&held, &uncertain, &root] {
        let backend = location
            .entry()
            .as_dir()
            .unwrap()
            .downcast::<ScriptedDirectory>()
            .unwrap();
        let retired = mem::take(&mut *backend.entries.lock());
        drop(retired);
    }
}

fn scripted_transaction_fs(domain: &Arc<VfsDomain>) -> Filesystem {
    let backend_domain = domain.clone();
    SimpleFs::new_with(domain, "effects".into(), 0, move |fs| {
        Arc::new(move |parent| scripted_transaction_dir(&backend_domain, &fs, parent))
    })
}

fn scripted_transaction_dir(
    domain: &Arc<VfsDomain>,
    fs: &Arc<SimpleFs>,
    parent: crate::WeakDirEntry,
) -> Arc<ScriptedDirectory> {
    Arc::new(ScriptedDirectory {
        transaction_domain: Some(domain.clone()),
        ordered_create: Some(OrderedCreate {
            fs: fs.clone(),
            parent,
            names: Arc::new(Mutex::new(())),
            before_completion: Arc::new(RawSpinLock::new(None)),
        }),
        ..Default::default()
    })
}

#[test]
fn shared_native_slot_revalidation_retires_only_the_old_view_binding() {
    let domain = VfsDomain::new();
    let initial = Arc::new(());
    let native = Arc::new(RawSpinLock::new(Some(initial.clone())));
    let view = || {
        let native = native.clone();
        let fs = SimpleFs::new_with(&domain, "shared-slot".into(), 0, move |fs| {
            Arc::new(move |this| {
                Arc::new(SharedSlotView {
                    fs: fs.clone(),
                    this,
                    native: native.clone(),
                })
            })
        });
        Mountpoint::new_root(&fs).root_location()
    };
    let left = view();
    let right = view();
    let left_old = left.lookup_no_follow("slot").unwrap().entry().downgrade();
    let right_old = right.lookup_no_follow("slot").unwrap();
    right.entry().as_dir().unwrap().clear_cached_entries();
    assert!(right.lookup_no_follow("slot").unwrap().ptr_eq(&right_old));

    // Model a native writer acting through another view of the same slot.
    {
        let _txn = domain.write_namespace();
        let removed = native.lock().take();
        assert!(Arc::ptr_eq(&removed.unwrap(), &initial));
    }
    let read = domain.read_namespace();
    assert!(matches!(
        left.lookup_no_follow_in(read.access(), "slot"),
        Err(VfsError::NotFound)
    ));
    assert!(left_old.upgrade().is_some_and(|old| !old.is_linked()));
    drop(read);
    assert!(
        left_old.upgrade().is_none(),
        "retirement runs after the read gate is released"
    );

    let replacement = Arc::new(());
    {
        let _txn = domain.write_namespace();
        *native.lock() = Some(replacement.clone());
    }
    let read = domain.read_namespace();
    assert_eq!(
        right_old.validate_namespace_origin_in(read.access()),
        Err(VfsError::NotFound)
    );
    assert!(!right_old.entry().is_linked());
    let right_new = right.lookup_no_follow_in(read.access(), "slot").unwrap();
    assert!(!right_new.ptr_eq(&right_old));
    assert!(Arc::ptr_eq(
        &*right_new.user_data().get::<Arc<()>>().unwrap(),
        &replacement
    ));
    assert!(Arc::ptr_eq(
        &*right_old.user_data().get::<Arc<()>>().unwrap(),
        &initial
    ));
}

struct SharedSlotView {
    fs: Arc<SimpleFs>,
    this: crate::WeakDirEntry,
    native: Arc<RawSpinLock<Option<Arc<()>>>>,
}

impl NodeOps for SharedSlotView {
    fn inode(&self) -> u64 {
        1
    }
    fn metadata(&self) -> VfsResult<Metadata> {
        Err(VfsError::Unsupported)
    }
    fn update_metadata(&self, _: MetadataUpdate) -> VfsResult<()> {
        Err(VfsError::Unsupported)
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

impl DirNodeOps for SharedSlotView {
    fn read_dir(&self, _: DirectoryCursor, _: &mut dyn DirEntrySink) -> VfsResult<usize> {
        Err(VfsError::Unsupported)
    }
    fn lookup(&self, _: ValidatedName<'_>) -> VfsResult<DirEntry> {
        Err(VfsError::Unsupported)
    }
    fn namespace_domain(&self) -> Option<&Arc<VfsDomain>> {
        Some(self.fs.domain())
    }
    fn namespace_lookup_policy(&self, _: &str) -> NamespaceLookupPolicy {
        NamespaceLookupPolicy::Revalidate
    }
    fn lookup_in(&self, _: NamespaceAccess<'_>, key: &NameKey) -> VfsResult<DirEntry> {
        let owner = self.native.lock().clone().ok_or(VfsError::NotFound)?;
        let entry = DirEntry::new_file(
            FileNode::new(SimpleFile::new_regular(self.fs.clone(), || Ok(""))),
            Reference::new(Some(self.this.upgrade().unwrap()), key.as_str().into()),
        );
        entry.user_data().insert(owner);
        Ok(entry)
    }
    fn revalidate_child_in(
        &self,
        _: NamespaceAccess<'_>,
        _: &NameKey,
        expected: &DirEntry,
    ) -> VfsResult<bool> {
        let expected = expected.user_data().get::<Arc<()>>().unwrap();
        Ok(self
            .native
            .lock()
            .as_ref()
            .is_some_and(|owner| Arc::ptr_eq(owner, &expected)))
    }
}

struct CheckParent<F>(F);

impl<F: Fn()> AccessPolicy for CheckParent<F> {
    fn check_access(&self, _: &Location, _: NodePermission) -> VfsResult<()> {
        (self.0)();
        Ok(())
    }

    fn check_sticky_delete(&self, _: &Location, _: &Location) -> VfsResult<()> {
        unreachable!("terminal pin only checks search")
    }

    fn check_hard_link(&self, _: &Location) -> VfsResult<()> {
        unreachable!("terminal pin only checks search")
    }
}

struct AttachmentBackend {
    filesystem: Filesystem,
    on_root: Box<dyn Fn() + Send + Sync>,
    preparations: AtomicUsize,
}

impl FilesystemOps for AttachmentBackend {
    fn domain(&self) -> &Arc<VfsDomain> {
        self.filesystem.domain()
    }

    fn name(&self) -> &str {
        self.filesystem.name()
    }

    fn root_dir(&self) -> DirEntry {
        self.preparations.fetch_add(1, Ordering::Relaxed);
        (self.on_root)();
        self.filesystem.root_dir()
    }

    fn stat(&self) -> VfsResult<StatFs> {
        self.filesystem.stat()
    }
}

fn ordered_filesystem(
    domain: &Arc<VfsDomain>,
    before_completion: Arc<RawSpinLock<Option<CreateCompletion>>>,
) -> Filesystem {
    SimpleFs::new_with(domain, "ordered".into(), 0, move |fs| {
        Arc::new(move |parent| {
            Arc::new(ScriptedDirectory {
                ordered_create: Some(OrderedCreate {
                    fs: fs.clone(),
                    parent,
                    names: Arc::new(Mutex::new(())),
                    before_completion: before_completion.clone(),
                }),
                ..Default::default()
            })
        })
    })
}

fn fixture() -> (Arc<DirNode>, Arc<ScriptedDirectory>) {
    let backend = Arc::new(ScriptedDirectory::default());
    (Arc::new(DirNode::new(backend.clone())), backend)
}

fn create_directory(directory: &DirNode, name: &str) -> DirEntry {
    directory
        .create(
            name,
            CreateSpec::Directory,
            CreateAttr::new(NodePermission::default(), 0, 0),
        )
        .unwrap()
}

fn assert_missing(directory: &DirNode, name: &str) {
    assert!(matches!(directory.lookup(name), Err(VfsError::NotFound)));
}

#[derive(Default)]
enum CachePolicy {
    #[default]
    PositiveAndNegative,
    PositiveOnly,
    Disabled,
    Mixed,
}

type CreateCompletion = Box<dyn FnOnce() -> VfsResult<()> + Send>;

struct OrderedCreate {
    fs: Arc<SimpleFs>,
    parent: crate::WeakDirEntry,
    names: Arc<Mutex<()>>,
    before_completion: Arc<RawSpinLock<Option<CreateCompletion>>>,
}

struct ScriptedDirectory {
    filesystem: ScriptedFilesystem,
    entries: RawSpinLock<HashMap<String, DirEntry>>,
    lookups: AtomicUsize,
    lookup_error: RawSpinLock<VfsError>,
    after_lookup: RawSpinLock<Option<Box<dyn FnOnce() + Send>>>,
    create_error: RawSpinLock<Option<VfsError>>,
    fail_after_create: AtomicBool,
    create_effect: AtomicUsize,
    policy: CachePolicy,
    generation: RawSpinLock<VfsResult<Option<u64>>>,
    ordered_create: Option<OrderedCreate>,
    transaction_domain: Option<Arc<VfsDomain>>,
}

impl Default for ScriptedDirectory {
    fn default() -> Self {
        Self {
            filesystem: ScriptedFilesystem(VfsDomain::new()),
            entries: RawSpinLock::new(HashMap::new()),
            lookups: AtomicUsize::new(0),
            lookup_error: RawSpinLock::new(VfsError::NotFound),
            after_lookup: RawSpinLock::new(None),
            create_error: RawSpinLock::new(None),
            fail_after_create: AtomicBool::new(false),
            create_effect: AtomicUsize::new(0),
            policy: CachePolicy::default(),
            generation: RawSpinLock::new(Ok(Some(0))),
            ordered_create: None,
            transaction_domain: None,
        }
    }
}

impl NodeOps for ScriptedDirectory {
    fn inode(&self) -> u64 {
        1
    }
    fn metadata(&self) -> VfsResult<Metadata> {
        Err(VfsError::Unsupported)
    }
    fn update_metadata(&self, _: MetadataUpdate) -> VfsResult<()> {
        Err(VfsError::Unsupported)
    }
    fn filesystem(&self) -> &dyn FilesystemOps {
        match &self.ordered_create {
            Some(ordered) => ordered.fs.as_ref(),
            None => &self.filesystem,
        }
    }
    fn sync(&self, _: bool) -> VfsResult<()> {
        Ok(())
    }
    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

impl DirNodeOps for ScriptedDirectory {
    fn namespace_domain(&self) -> Option<&Arc<VfsDomain>> {
        self.transaction_domain.as_ref()
    }

    fn lookup_in(&self, _: NamespaceAccess<'_>, key: &NameKey) -> VfsResult<DirEntry> {
        self.lookup(ValidatedName::parse(key.as_str())?)
    }

    fn namespace_mut_ops(&self) -> VfsResult<&dyn NamespaceDirMutOps> {
        Ok(self)
    }

    fn ordered_namespace(&self) -> Option<&Arc<Mutex<()>>> {
        self.ordered_create.as_ref().map(|ordered| &ordered.names)
    }

    fn is_cacheable(&self) -> bool {
        !matches!(self.policy, CachePolicy::Disabled)
    }
    fn is_cacheable_child(&self, name: &str) -> bool {
        self.is_cacheable()
            && !(matches!(self.policy, CachePolicy::Mixed) && name.starts_with("volatile"))
    }
    fn negative_cache_generation(&self) -> VfsResult<Option<u64>> {
        if matches!(self.policy, CachePolicy::PositiveOnly) {
            Ok(None)
        } else {
            *self.generation.lock()
        }
    }

    fn lookup(&self, name: crate::path::ValidatedName<'_>) -> VfsResult<DirEntry> {
        let name = name.as_str();
        self.lookups.fetch_add(1, Ordering::Relaxed);
        let result = self
            .entries
            .lock()
            .get(name)
            .cloned()
            .ok_or(*self.lookup_error.lock());
        let callback = self.after_lookup.lock().take();
        if let Some(callback) = callback {
            callback();
        }
        result
    }

    fn read_dir(&self, _: DirectoryCursor, _: &mut dyn DirEntrySink) -> VfsResult<usize> {
        Err(VfsError::Unsupported)
    }

    fn mut_ops(&self) -> VfsResult<&dyn DirMutOps> {
        Ok(self)
    }
}

impl DirMutOps for ScriptedDirectory {
    fn create_regular_with_outcome(
        &self,
        name: ValidatedName<'_>,
        attr: CreateAttr,
    ) -> CreateOutcome {
        if let Some(error) = *self.create_error.lock() {
            return CreateOutcome::NotInstalled(error);
        }
        match self.create_with_outcome(name, CreateSpec::Regular, attr) {
            Ok(installed) => match self.create_effect.load(Ordering::Relaxed) {
                0 => CreateOutcome::Installed(installed),
                1 => CreateOutcome::InstalledWithoutEntry(VfsError::Io),
                2 => CreateOutcome::Indeterminate(VfsError::AlreadyExists),
                _ => unreachable!(),
            },
            Err(error) => CreateOutcome::Indeterminate(error),
        }
    }

    fn create_with_outcome(
        &self,
        name: ValidatedName<'_>,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> VfsResult<InstalledEntry> {
        if let Some(error) = *self.create_error.lock() {
            return Err(error);
        }
        let Some(ordered) = &self.ordered_create else {
            return self.create(name, spec, attr).map(|entry| InstalledEntry {
                entry,
                status: Ok(()),
            });
        };
        assert!(matches!(spec, CreateSpec::Regular));
        let parent = ordered.parent.upgrade().unwrap();
        let file = SimpleFile::new_regular(ordered.fs.clone(), || Ok(""));
        let entry = DirEntry::new_file(
            FileNode::new(file),
            Reference::new(Some(parent), name.as_str().into()),
        );
        assert!(
            self.entries
                .lock()
                .insert(name.as_str().into(), entry.clone())
                .is_none()
        );
        let completion = ordered.before_completion.lock().take();
        let status = completion.map_or(Ok(()), |complete| complete());
        Ok(InstalledEntry { entry, status })
    }

    fn create(
        &self,
        name: ValidatedName<'_>,
        _: CreateSpec<'_>,
        _: CreateAttr,
    ) -> VfsResult<DirEntry> {
        let entry = DirEntry::new_dir(
            |_| DirNode::new(Arc::new(Self::default())),
            Reference::root(),
        );
        self.entries
            .lock()
            .insert(name.as_str().into(), entry.clone());
        if let Ok(Some(generation)) = &mut *self.generation.lock() {
            *generation += 1;
        }
        if self.fail_after_create.load(Ordering::Relaxed) {
            Err(VfsError::Io)
        } else {
            Ok(entry)
        }
    }

    fn link(&self, _: &str, _: &DirEntry) -> VfsResult<DirEntry> {
        Err(VfsError::Unsupported)
    }

    fn unlink(&self, _: &str, _: bool) -> VfsResult<()> {
        Err(VfsError::Unsupported)
    }

    fn rename(&self, _: &str, _: &DirNode, _: &str, _: RenameOptions) -> VfsResult<()> {
        Err(VfsError::Unsupported)
    }
}

impl NamespaceDirMutOps for ScriptedDirectory {
    fn create_in(
        &self,
        _: &mut NamespaceWrite<'_>,
        slot: &CanonicalSlot<'_>,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> NamespaceOutcome<InstallEffect> {
        if matches!(spec, CreateSpec::Directory) {
            let directory = self.ordered_create.as_ref().unwrap();
            let domain = self.transaction_domain.as_ref().unwrap();
            let key = slot.key().as_str();
            let entry = DirEntry::new_dir(
                |this| DirNode::new(scripted_transaction_dir(domain, &directory.fs, this)),
                Reference::new(Some(slot.parent().clone()), key.into()),
            );
            let retired = self.entries.lock().insert(key.into(), entry.clone());
            assert!(retired.is_none());
            return NamespaceOutcome::committed(InstallEffect::Installed(entry));
        }
        let installed = self
            .create_with_outcome(slot.spelling(), spec, attr)
            .unwrap();
        NamespaceOutcome {
            effect: InstallEffect::Installed(installed.entry),
            status: installed.status,
        }
    }

    fn link_in(
        &self,
        _: &mut NamespaceWrite<'_>,
        _: &CanonicalSlot<'_>,
        _: &DirEntry,
    ) -> NamespaceOutcome<InstallEffect> {
        unreachable!("the fault scenario does not link")
    }

    fn unlink_in(
        &self,
        _: &mut NamespaceWrite<'_>,
        _: &CanonicalSlot<'_>,
    ) -> NamespaceOutcome<RemoveEffect> {
        NamespaceOutcome::rejected(RemoveEffect::Indeterminate, VfsError::StorageFull)
    }

    fn rename_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        source: &CanonicalSlot<'_>,
        target: &CanonicalSlot<'_>,
        _: RenameOptions,
    ) -> NamespaceOutcome<RenameEffect> {
        let key = target.key().as_str().to_owned();
        let retired = {
            let mut entries = self.entries.lock();
            let previous = entries.remove(source.key().as_str()).unwrap();
            entries.insert(key, previous)
        };
        txn.defer(move || drop(retired));
        NamespaceOutcome {
            effect: RenameEffect {
                source: SlotAfter::Absent,
                target: SlotAfter::Source,
            },
            status: Err(VfsError::StorageFull),
        }
    }
}

#[derive(Debug)]
struct ScriptedFilesystem(Arc<VfsDomain>);

impl FilesystemOps for ScriptedFilesystem {
    fn domain(&self) -> &Arc<VfsDomain> {
        &self.0
    }

    fn name(&self) -> &str {
        "scripted-directory"
    }
    fn root_dir(&self) -> DirEntry {
        panic!("not used by directory cache tests")
    }
    fn stat(&self) -> VfsResult<StatFs> {
        Err(VfsError::Unsupported)
    }
}
