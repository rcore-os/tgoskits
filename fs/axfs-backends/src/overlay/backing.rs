//! Held native bindings and independently shared merged inode owners.

use alloc::{
    collections::BTreeMap,
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    any::Any,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use ax_sync::{Mutex, RawSpinLock};
use axfs_ng_vfs::{
    DirEntry, FileExtentMap, FileExtentTarget, FileNode, FileRangeOperation, FilesystemId,
    FilesystemOps, InodeIdentityReservation, InodeIdentityToken, Location, Metadata,
    MetadataUpdate, NodeFlags, NodeOps, NodeType, Reference, RegularFileOps, SymlinkOps, TypeMap,
    VfsResult, WeakDirEntry, XattrOps, XattrSetMode,
};

use super::{
    OverlayFs,
    copy_up::{open_read, open_write},
};

#[derive(Clone)]
pub(super) enum OverlayBacking {
    Lower {
        selected: Location,
    },
    Upper {
        selected: Location,
    },
    Directory {
        upper: Option<Location>,
        lowers: Arc<[Location]>,
    },
}

impl OverlayBacking {
    pub(super) fn leaf(selected: Location, upper: bool) -> Self {
        if upper {
            Self::Upper { selected }
        } else {
            Self::Lower { selected }
        }
    }

    pub(super) fn selected(&self) -> Option<&Location> {
        match self {
            Self::Lower { selected } | Self::Upper { selected } => Some(selected),
            Self::Directory { upper, lowers } => upper.as_ref().or_else(|| lowers.first()),
        }
    }

    pub(super) fn upper(&self) -> Option<&Location> {
        match self {
            Self::Upper { selected } => Some(selected),
            Self::Directory { upper, .. } => upper.as_ref(),
            Self::Lower { .. } => None,
        }
    }

    pub(super) fn same_binding(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Lower { selected: a }, Self::Lower { selected: b })
            | (Self::Upper { selected: a }, Self::Upper { selected: b }) => a.ptr_eq(b),
            (
                Self::Directory {
                    upper: a,
                    lowers: la,
                },
                Self::Directory {
                    upper: b,
                    lowers: lb,
                },
            ) => match (a, b) {
                (Some(a), Some(b)) => a.ptr_eq(b),
                (None, None) => la.first().zip(lb.first()).is_some_and(|(a, b)| a.ptr_eq(b)),
                _ => false,
            },
            _ => false,
        }
    }
}

/// Inode equality is meaningful only inside one native filesystem.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct NativeInode {
    filesystem: FilesystemId,
    inode: u64,
    upper: bool,
}

impl NativeInode {
    pub(super) fn of(location: &Location, upper: bool) -> Self {
        Self {
            filesystem: location.mountpoint().filesystem_id(),
            inode: location.inode(),
            upper,
        }
    }
}

/// Pure identity reservation for a merged overlay node (file or directory).
///
/// Holds no `Location`, `DirEntry`, or strong `OverlayFs` reference so that
/// retaining a watch identity across dentry cache eviction never blocks final
/// unlink retirement or filesystem unmount.
pub(super) struct OverlayIdentity {
    fs: Weak<OverlayFs>,
    inode: u64,
    keys: RawSpinLock<Vec<NativeInode>>,
}

impl InodeIdentityReservation for OverlayIdentity {}

impl OverlayIdentity {
    pub(super) fn inode(&self) -> u64 {
        self.inode
    }

    pub(super) fn bind_key(self: &Arc<Self>, fs: &OverlayFs, key: NativeInode) {
        let mut table = fs.identities.0.lock_irqsave();
        let mut keys = self.keys.lock_irqsave();
        if !keys.contains(&key) {
            keys.push(key);
        }
        table.insert(key, Arc::downgrade(self));
    }

    pub(super) fn detach(&self, fs: &OverlayFs) {
        let mut table = fs.identities.0.lock_irqsave();
        let keys = core::mem::take(&mut *self.keys.lock_irqsave());
        for key in keys {
            if table
                .get(&key)
                .is_some_and(|existing| core::ptr::eq(existing.as_ptr(), self))
            {
                table.remove(&key);
            }
        }
    }
}

impl Drop for OverlayIdentity {
    fn drop(&mut self) {
        let this: *const Self = self;
        if let Some(fs) = self.fs.upgrade() {
            let mut table = fs.identities.0.lock_irqsave();
            for key in self.keys.get_mut().drain(..) {
                if table
                    .get(&key)
                    .is_some_and(|existing| core::ptr::eq(existing.as_ptr(), this))
                {
                    table.remove(&key);
                }
            }
        }
    }
}

#[derive(Default)]
pub(super) struct IdentityRegistry(RawSpinLock<BTreeMap<NativeInode, Weak<OverlayIdentity>>>);

impl IdentityRegistry {
    pub(super) fn get_or_create(
        &self,
        fs: &Arc<OverlayFs>,
        key: NativeInode,
    ) -> Arc<OverlayIdentity> {
        let mut table = self.0.lock_irqsave();
        if let Some(existing) = table.get(&key).and_then(Weak::upgrade) {
            return existing;
        }
        let identity = Arc::new(OverlayIdentity {
            fs: Arc::downgrade(fs),
            inode: fs.allocate_inode(),
            keys: RawSpinLock::new(alloc::vec![key]),
        });
        table.insert(key, Arc::downgrade(&identity));
        identity
    }

    pub(super) fn create_unindexed(&self, fs: &Arc<OverlayFs>) -> Arc<OverlayIdentity> {
        Arc::new(OverlayIdentity {
            fs: Arc::downgrade(fs),
            inode: fs.allocate_inode(),
            keys: RawSpinLock::new(Vec::new()),
        })
    }
}

#[derive(Default)]
pub(super) struct InodeOwners(Mutex<BTreeMap<NativeInode, Weak<InodeOwner>>>);

struct InodeState {
    upper: Option<Location>,
    copied_slots: Vec<Location>,
    installed_key: Option<NativeInode>,
}

pub(super) struct InodeOwner {
    fs: Weak<OverlayFs>,
    identity: Arc<OverlayIdentity>,
    user_data: RawSpinLock<TypeMap>,
    origin: Location,
    origin_is_upper: bool,
    origin_key: Option<NativeInode>,
    state: Mutex<InodeState>,
    removed_lower_slots: AtomicU64,
    removed: AtomicBool,
}

impl InodeOwners {
    fn select(&self, fs: &Arc<OverlayFs>, binding: &OverlayBacking) -> Arc<InodeOwner> {
        let location = binding.selected().expect("leaf has a backing");
        let upper = binding.upper().is_some();
        let key = NativeInode::of(location, upper);
        let found = self.0.lock().get(&key).cloned();
        let registered = if let Some(owner) = found.and_then(|found| found.upgrade()) {
            // The very lower slot that this owner covered may be revealed
            // later, e.g. after an external removal of its copied upper.
            // That fresh binding must not be given the old upper data.
            if upper
                || !owner
                    .state
                    .lock()
                    .copied_slots
                    .iter()
                    .any(|old| old.ptr_eq(location))
            {
                return owner;
            }
            false
        } else {
            true
        };
        let identity = if registered {
            fs.identities.get_or_create(fs, key)
        } else {
            fs.identities.create_unindexed(fs)
        };
        let owner = Arc::new(InodeOwner {
            fs: Arc::downgrade(fs),
            identity,
            user_data: RawSpinLock::default(),
            origin: location.clone(),
            origin_is_upper: upper,
            origin_key: registered.then_some(key),
            state: Mutex::new(InodeState {
                upper: upper.then(|| location.clone()),
                copied_slots: Vec::new(),
                installed_key: None,
            }),
            removed_lower_slots: AtomicU64::new(0),
            removed: AtomicBool::new(false),
        });
        if registered {
            self.0.lock().insert(key, Arc::downgrade(&owner));
        }
        owner
    }
}

impl InodeOwner {
    fn current(&self) -> Location {
        self.upper().unwrap_or_else(|| self.origin.clone())
    }

    pub(super) fn upper(&self) -> Option<Location> {
        self.state.lock().upper.clone()
    }

    pub(super) fn retain_identity(&self) -> InodeIdentityToken {
        InodeIdentityToken::new(self.identity.clone())
    }

    /// Updates lifecycle state after one merged namespace binding (via unlink
    /// or rename overwrite) has definitively disappeared.
    ///
    /// Marks the owner for terminal retirement only when zero merged aliases
    /// remain:
    /// - upper-origin owners require `upper.metadata().nlink == 0`;
    /// - lower-origin owners require `upper_nlink == 0` and all lower hardlink
    ///   aliases accounted for by copy-up promotion or lower-slot removal.
    ///
    /// Metadata failures are treated as indeterminate and never trigger
    /// premature retirement.
    pub(super) fn record_binding_removed(&self, fs: &OverlayFs, was_upper_binding: bool) {
        if !self.origin_is_upper && !was_upper_binding {
            self.removed_lower_slots.fetch_add(1, Ordering::AcqRel);
        }

        let zero_links = if self.origin_is_upper {
            self.upper()
                .is_some_and(|upper| upper.metadata().is_ok_and(|meta| meta.nlink == 0))
        } else {
            let Ok(origin_meta) = self.origin.metadata() else {
                return;
            };
            let upper_nlink = match self.upper() {
                Some(upper) => match upper.metadata() {
                    Ok(meta) => meta.nlink,
                    Err(_) => return,
                },
                None => 0,
            };
            let copied_count = self.state.lock().copied_slots.len() as u64;
            let removed_lower = self.removed_lower_slots.load(Ordering::Acquire);
            upper_nlink == 0 && copied_count.saturating_add(removed_lower) >= origin_meta.nlink
        };

        if zero_links {
            self.removed.store(true, Ordering::Release);
            self.identity.detach(fs);
        }
    }

    pub(super) fn copied(
        self: &Arc<Self>,
        fs: &OverlayFs,
        upper: &Location,
        lower: Option<Location>,
    ) {
        let key = NativeInode::of(upper, true);
        {
            let mut state = self.state.lock();
            if state.upper.is_none() {
                state.upper = Some(upper.clone());
                state.installed_key = Some(key);
            }
            if let Some(lower) = lower {
                state.copied_slots.push(lower);
            }
        }
        self.identity.bind_key(fs, key);
        fs.owners.0.lock().insert(key, Arc::downgrade(self));
    }
}

impl Drop for InodeOwner {
    fn drop(&mut self) {
        if let Some(fs) = self.fs.upgrade() {
            {
                let mut owners = fs.owners.0.lock();
                for key in [self.origin_key, self.state.get_mut().installed_key]
                    .into_iter()
                    .flatten()
                {
                    if owners
                        .get(&key)
                        .is_some_and(|owner| core::ptr::eq(owner.as_ptr(), self))
                    {
                        owners.remove(&key);
                    }
                }
            }
            if *self.removed.get_mut() {
                fs.notify_inode_retired(self.identity.inode());
            }
        }
    }
}

pub(super) struct OverlayFile {
    pub(super) fs: Arc<OverlayFs>,
    pub(super) this: WeakDirEntry,
    pub(super) binding: Mutex<OverlayBacking>,
    pub(super) owner: Arc<InodeOwner>,
}

impl OverlayFile {
    pub(super) fn entry(
        fs: &Arc<OverlayFs>,
        binding: OverlayBacking,
        reference: Reference,
    ) -> VfsResult<DirEntry> {
        let kind = binding.selected().expect("leaf has a backing").node_type();
        let owner = fs.owners.select(fs, &binding);
        let build = |this| {
            Arc::new(Self {
                fs: fs.clone(),
                this,
                binding: Mutex::new(binding),
                owner,
            })
        };
        Ok(match kind {
            NodeType::RegularFile => {
                DirEntry::new_file_cyclic(|this| FileNode::new(build(this)), reference)
            }
            NodeType::Symlink => DirEntry::new_symlink_cyclic(|this| build(this), reference),
            special => {
                DirEntry::new_special_cyclic(|this| build(this), special.try_into()?, reference)
            }
        })
    }

    pub(super) fn current(&self) -> Location {
        self.owner.current()
    }
}

impl NodeOps for OverlayFile {
    fn inode(&self) -> u64 {
        self.owner.identity.inode()
    }

    fn metadata(&self) -> VfsResult<Metadata> {
        let mut metadata = self.current().metadata()?;
        metadata.inode = self.inode();
        Ok(metadata)
    }

    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()> {
        self.ensure_upper()?.update_metadata(update)
    }

    fn filesystem(&self) -> &dyn FilesystemOps {
        self.fs.as_ref()
    }

    fn sync(&self, data_only: bool) -> VfsResult<()> {
        self.current().sync(data_only)
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }

    fn flags(&self) -> NodeFlags {
        (self.current().flags() & !NodeFlags::ALWAYS_CACHE) | NodeFlags::NON_CACHEABLE
    }

    fn inode_user_data(&self) -> Option<&RawSpinLock<TypeMap>> {
        Some(&self.owner.user_data)
    }

    fn retain_inode_identity(&self) -> Option<InodeIdentityToken> {
        Some(self.owner.retain_identity())
    }

    fn xattr_ops(&self) -> Option<&dyn XattrOps> {
        Some(self)
    }
}

impl XattrOps for OverlayFile {
    fn get_xattr(&self, name: &[u8]) -> VfsResult<Vec<u8>> {
        self.current().get_xattr(name)
    }

    fn list_xattrs(&self) -> VfsResult<Vec<Vec<u8>>> {
        self.current().list_xattrs()
    }

    fn set_xattr(&self, name: &[u8], value: &[u8], mode: XattrSetMode) -> VfsResult<()> {
        self.ensure_upper()?.set_xattr(name, value, mode)
    }

    fn remove_xattr(&self, name: &[u8]) -> VfsResult<()> {
        self.current().get_xattr(name)?;
        self.ensure_upper()?.remove_xattr(name)
    }
}

impl SymlinkOps for OverlayFile {
    fn read_link(&self) -> VfsResult<String> {
        self.current().read_link()
    }

    fn has_immutable_target(&self) -> bool {
        self.current()
            .entry()
            .as_symlink()
            .is_ok_and(|link| link.has_immutable_target())
    }
}

impl RegularFileOps for OverlayFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        open_read(self.current())?.read_at(buf, offset)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        open_write(self.ensure_upper()?)?.write_at(buf, offset)
    }

    fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
        open_write(self.ensure_upper()?)?.backend()?.append(buf)
    }

    fn set_len(&self, len: u64) -> VfsResult<()> {
        open_write(self.ensure_upper()?)?.set_len(len)
    }

    fn operate_range(&self, offset: u64, len: u64, operation: FileRangeOperation) -> VfsResult<()> {
        open_write(self.ensure_upper()?)?
            .backend()?
            .operate_range(offset, len, operation)
    }

    fn map_extents(
        &self,
        offset: u64,
        len: u64,
        target: FileExtentTarget,
        extent_limit: usize,
    ) -> VfsResult<FileExtentMap> {
        self.current()
            .entry()
            .as_file()?
            .map_extents(offset, len, target, extent_limit)
    }
}
