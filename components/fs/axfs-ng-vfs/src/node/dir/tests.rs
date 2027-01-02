//! Deterministic backend interleavings exercise the actual DirNode cache.

use alloc::{string::String, sync::Arc};
use core::{
    any::Any,
    mem,
    sync::atomic::{AtomicUsize, Ordering},
};

use hashbrown::HashMap;

use super::*;
use crate::{
    AccessPolicy, FileNode, Filesystem, FilesystemOps, Location, Metadata, MetadataUpdate,
    Mountpoint, NamespaceAccess, NamespaceWrite, Reference, VfsDomain,
    tree::{SimpleFile, SimpleFs},
};

#[test]
fn readonly_publication_respects_active_namespace_writes() {
    let fs = scripted_transaction_fs(&VfsDomain::new());
    let mount = Mountpoint::new_root(&fs);
    let alias = Mountpoint::new_root(&fs);
    let writer = mount.reserve_namespace_write().unwrap();
    assert_eq!(mount.set_readonly(true), Err(VfsError::ResourceBusy));
    assert_eq!(
        alias.set_filesystem_readonly(true),
        Err(VfsError::ResourceBusy)
    );
    let before = alias.mount_options();
    assert_eq!(
        alias.remount_filesystem(true, |options| options
            .flags
            .insert(crate::MountFlags::NO_EXEC)),
        Err(VfsError::ResourceBusy)
    );
    assert_eq!(alias.mount_options(), before);
    alias.set_readonly(true).unwrap();
    assert!(!mount.is_readonly());
    drop(writer);
    alias.set_filesystem_readonly(true).unwrap();
    assert!(matches!(
        mount.reserve_namespace_write(),
        Err(VfsError::ReadOnlyFilesystem)
    ));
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
    let source_pos = source.position();
    assert_eq!(source_pos.binding, crate::LocationBinding::Indeterminate);
    assert!(
        source_pos
            .parent
            .as_ref()
            .is_some_and(|parent| parent.ptr_eq(&root))
    );
    assert_eq!(source_pos.name.as_ref(), "after");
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
    SimpleFs::new_with(domain, "effects".into(), 0, move |fs| {
        Arc::new(move |_| ScriptedDirectory::new(&fs))
    })
}
#[test]
fn shared_native_slot_revalidation_retires_only_the_old_view_binding() {
    let domain = VfsDomain::new();
    let initial = Arc::new(());
    let native = Arc::new(RawSpinLock::new_initialized(Some(initial.clone())));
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
    // The root is stable, but a resident native slot still needs its owner.
    let epoch = domain.stable_epoch();
    assert!(right.has_stable_origin(&domain, epoch));
    assert!(!right_old.has_stable_origin(&domain, epoch));
    assert!(right.lookup_cached_at("slot", epoch).is_none());
    right.entry().as_dir().unwrap().clear_cached_entries();
    assert!(right.lookup_no_follow("slot").unwrap().ptr_eq(&right_old));

    // Model a native writer acting through another view of the same slot.
    {
        let _txn = domain.write_namespace();
        assert!(!right.has_stable_origin(&domain, epoch));
        assert!(!right.has_stable_origin(&domain, domain.namespace_epoch()));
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

struct ScriptedDirectory {
    fs: Arc<SimpleFs>,
    entries: RawSpinLock<HashMap<String, DirEntry>>,
    lookups: AtomicUsize,
}

impl ScriptedDirectory {
    fn new(fs: &Arc<SimpleFs>) -> Arc<Self> {
        Arc::new(Self {
            fs: fs.clone(),
            entries: RawSpinLock::new_initialized(HashMap::new()),
            lookups: AtomicUsize::new(0),
        })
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
        self.fs.as_ref()
    }
    fn sync(&self, _: bool) -> VfsResult<()> {
        Ok(())
    }
    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

impl DirNodeOps for ScriptedDirectory {
    fn lookup_in(&self, _: NamespaceAccess<'_>, key: &NameKey) -> VfsResult<DirEntry> {
        self.lookups.fetch_add(1, Ordering::Relaxed);
        self.entries
            .lock()
            .get(key.as_str())
            .cloned()
            .ok_or(VfsError::NotFound)
    }
    fn namespace_mut_ops(&self) -> VfsResult<&dyn NamespaceDirMutOps> {
        Ok(self)
    }
    fn read_dir(&self, _: DirectoryCursor, _: &mut dyn DirEntrySink) -> VfsResult<usize> {
        Err(VfsError::Unsupported)
    }
}

impl NamespaceDirMutOps for ScriptedDirectory {
    fn create_in(
        &self,
        _: &mut NamespaceWrite<'_>,
        slot: &CanonicalSlot<'_>,
        spec: CreateSpec<'_>,
        _: CreateAttr,
    ) -> NamespaceOutcome<InstallEffect> {
        let key = slot.key().as_str();
        let reference = Reference::new(Some(slot.parent().clone()), key.into());
        let entry = match spec {
            CreateSpec::Directory => {
                DirEntry::new_dir(|_| DirNode::new(Self::new(&self.fs)), reference)
            }
            CreateSpec::Regular => DirEntry::new_file(
                FileNode::new(SimpleFile::new_regular(self.fs.clone(), || Ok(""))),
                reference,
            ),
            _ => unreachable!(),
        };
        assert!(
            self.entries
                .lock()
                .insert(key.into(), entry.clone())
                .is_none()
        );
        NamespaceOutcome::committed(InstallEffect::Installed(entry))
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
        let key = String::from(target.key().as_str());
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
