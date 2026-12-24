//! Held native bindings and independently shared merged inode owners.

use alloc::{
    collections::BTreeMap,
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    any::Any,
    sync::atomic::{AtomicBool, Ordering},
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

/// Native inode key paired with any pure identity reservation required by its
/// backing filesystem (e.g. FAT's slab-backed inode allocator).
///
/// Constructed exclusively from a live native `Location` so callers cannot
/// insert a bare numeric key without propagating its underlying reservation.
struct NativeKeyBinding {
    key: NativeInode,
    reservation: Option<InodeIdentityToken>,
}

impl NativeKeyBinding {
    fn from_location(location: &Location, upper: bool) -> Self {
        Self {
            key: NativeInode::of(location, upper),
            reservation: location.entry().retain_inode_identity(),
        }
    }
}

/// Pure metadata identifier for one lower-layer namespace slot.
///
/// Holds no `Location`, `DirEntry`, `Mountpoint`, or filesystem strong
/// references so retaining watch identity never pins caches or mounts.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct LowerSlotKey {
    parent_filesystem: FilesystemId,
    parent_inode: u64,
    name: Arc<str>,
}

struct LowerSlotBinding {
    key: LowerSlotKey,
    parent_reservation: Option<InodeIdentityToken>,
}

impl LowerSlotBinding {
    fn from_location(location: &Location) -> Option<Self> {
        let pos = location.position();
        let parent = pos.parent?;
        if pos.name.is_empty() {
            return None;
        }
        Some(Self {
            key: LowerSlotKey {
                parent_filesystem: parent.mountpoint().filesystem_id(),
                parent_inode: parent.inode(),
                name: pos.name,
            },
            parent_reservation: parent.entry().retain_inode_identity(),
        })
    }
}

#[derive(Default)]
struct LowerAliasState {
    /// True for files whose merged identity originated in a lower layer.
    origin_is_lower: bool,
    /// Lower-layer link count observed for a lower-origin file.
    initial_nlink: Option<u64>,
    /// Lower namespace slots promoted to upper via copy-up.
    copied_slots: BTreeMap<LowerSlotKey, Option<InodeIdentityToken>>,
    /// Lower namespace slots hidden/removed via unlink or rename overwrite.
    removed_slots: BTreeMap<LowerSlotKey, Option<InodeIdentityToken>>,
    /// Last authoritative upper `nlink` observed once an upper copy exists.
    last_known_upper_nlink: u64,
}

impl LowerAliasState {
    fn new_for_file(origin_is_lower: bool, initial_nlink: Option<u64>) -> Self {
        Self {
            origin_is_lower,
            initial_nlink,
            copied_slots: BTreeMap::new(),
            removed_slots: BTreeMap::new(),
            last_known_upper_nlink: 0,
        }
    }

    fn has_copied_slot(&self, key: &LowerSlotKey) -> bool {
        self.copied_slots.contains_key(key)
    }

    fn consumed_lower_count(&self) -> u64 {
        let mut count = self.copied_slots.len() as u64;
        for key in self.removed_slots.keys() {
            if !self.copied_slots.contains_key(key) {
                count = count.saturating_add(1);
            }
        }
        count
    }

    fn drain_tokens(&mut self, out: &mut Vec<Option<InodeIdentityToken>>) {
        for (_, token) in core::mem::take(&mut self.copied_slots) {
            out.push(token);
        }
        for (_, token) in core::mem::take(&mut self.removed_slots) {
            out.push(token);
        }
    }
}

struct IdentityState {
    keys: BTreeMap<NativeInode, Option<InodeIdentityToken>>,
    lower_aliases: LowerAliasState,
}

/// Pure identity reservation for a merged overlay node (file or directory).
///
/// Holds no `Location`, `DirEntry`, `InodeOwner`, or strong `OverlayFs`
/// reference so retaining a watch identity across dentry cache eviction never
/// blocks final unlink retirement or filesystem unmount, while still
/// propagating backing pure identity reservations (e.g. FAT) and persistent
/// lower-alias accounting.
pub(super) struct OverlayIdentity {
    fs: Weak<OverlayFs>,
    inode: u64,
    state: RawSpinLock<IdentityState>,
    retired: AtomicBool,
    retirement_notified: AtomicBool,
}

impl InodeIdentityReservation for OverlayIdentity {}

impl OverlayIdentity {
    pub(super) fn inode(&self) -> u64 {
        self.inode
    }

    pub(super) fn bind_location(
        self: &Arc<Self>,
        fs: &OverlayFs,
        location: &Location,
        upper: bool,
    ) {
        let binding = NativeKeyBinding::from_location(location, upper);
        let replaced = {
            let mut table = fs.identities.0.lock_irqsave();
            let mut state = self.state.lock_irqsave();
            let prev = state.keys.insert(binding.key, binding.reservation);
            table.insert(binding.key, Arc::downgrade(self));
            prev
        };
        // Drop any displaced backing reservation outside both registry locks.
        drop(replaced);
    }

    fn record_copy_up(&self, lower_slot: Option<LowerSlotBinding>, upper_nlink: Option<u64>) {
        let replaced = {
            let mut state = self.state.lock_irqsave();
            if let Some(nlink) = upper_nlink {
                state.lower_aliases.last_known_upper_nlink = nlink;
            }
            lower_slot.and_then(|slot| {
                state
                    .lower_aliases
                    .copied_slots
                    .insert(slot.key, slot.parent_reservation)
            })
        };
        drop(replaced);
    }

    fn record_removed_lower_slot(&self, lower_slot: LowerSlotBinding) {
        let replaced = {
            let mut state = self.state.lock_irqsave();
            state
                .lower_aliases
                .removed_slots
                .insert(lower_slot.key, lower_slot.parent_reservation)
        };
        drop(replaced);
    }

    fn record_upper_nlink(&self, upper_nlink: u64) {
        self.state
            .lock_irqsave()
            .lower_aliases
            .last_known_upper_nlink = upper_nlink;
    }

    fn has_copied_lower_slot(&self, slot: &LowerSlotKey) -> bool {
        self.state
            .lock_irqsave()
            .lower_aliases
            .has_copied_slot(slot)
    }

    pub(super) fn mark_retired_and_detach(&self, fs: &OverlayFs) {
        if !self.retired.swap(true, Ordering::AcqRel) {
            self.detach(fs);
        }
    }

    pub(super) fn claim_retirement_notification(&self) -> bool {
        self.retired.load(Ordering::Acquire)
            && !self.retirement_notified.swap(true, Ordering::AcqRel)
    }

    fn detach(&self, fs: &OverlayFs) {
        let detached_tokens = {
            let mut table = fs.identities.0.lock_irqsave();
            let mut state = self.state.lock_irqsave();
            let keys = core::mem::take(&mut state.keys);
            let mut tokens = Vec::with_capacity(keys.len());
            for (key, token) in keys {
                if table
                    .get(&key)
                    .is_some_and(|existing| core::ptr::eq(existing.as_ptr(), self))
                {
                    table.remove(&key);
                }
                tokens.push(token);
            }
            state.lower_aliases.drain_tokens(&mut tokens);
            tokens
        };
        // Release backing identity tokens outside all overlay registry locks.
        drop(detached_tokens);
    }
}

impl Drop for OverlayIdentity {
    fn drop(&mut self) {
        let this: *const Self = self;
        let state = self.state.get_mut();
        let keys = core::mem::take(&mut state.keys);
        let mut tokens = Vec::with_capacity(keys.len());
        if let Some(fs) = self.fs.upgrade() {
            let mut table = fs.identities.0.lock_irqsave();
            for (key, token) in keys {
                if table
                    .get(&key)
                    .is_some_and(|existing| core::ptr::eq(existing.as_ptr(), this))
                {
                    table.remove(&key);
                }
                tokens.push(token);
            }
        } else {
            for (_, token) in keys {
                tokens.push(token);
            }
        }
        state.lower_aliases.drain_tokens(&mut tokens);
        // Drop all backing identity tokens outside the overlay registry lock.
        drop(tokens);
    }
}

#[derive(Default)]
pub(super) struct IdentityRegistry(RawSpinLock<BTreeMap<NativeInode, Weak<OverlayIdentity>>>);

impl IdentityRegistry {
    pub(super) fn get_or_create_for_dir(
        &self,
        fs: &Arc<OverlayFs>,
        location: &Location,
        upper: bool,
    ) -> Arc<OverlayIdentity> {
        let binding = NativeKeyBinding::from_location(location, upper);
        let existing = {
            let mut table = self.0.lock_irqsave();
            if let Some(existing) = table.get(&binding.key).and_then(Weak::upgrade) {
                Some(existing)
            } else {
                let mut keys = BTreeMap::new();
                keys.insert(binding.key, binding.reservation);
                let identity = Arc::new(OverlayIdentity {
                    fs: Arc::downgrade(fs),
                    inode: fs.allocate_inode(),
                    state: RawSpinLock::new(IdentityState {
                        keys,
                        lower_aliases: LowerAliasState::default(),
                    }),
                    retired: AtomicBool::new(false),
                    retirement_notified: AtomicBool::new(false),
                });
                table.insert(binding.key, Arc::downgrade(&identity));
                return identity;
            }
        };
        // Drop the unused native reservation outside the registry lock.
        drop(binding);
        existing.expect("existing overlay identity")
    }

    fn get_or_create_for_file(
        &self,
        fs: &Arc<OverlayFs>,
        location: &Location,
        upper: bool,
        lower_slot: Option<&LowerSlotKey>,
    ) -> (Arc<OverlayIdentity>, bool) {
        let binding = NativeKeyBinding::from_location(location, upper);
        let initial_lower_nlink = (!upper)
            .then(|| location.metadata().ok().map(|meta| meta.nlink))
            .flatten();
        let existing = {
            let mut table = self.0.lock_irqsave();
            if let Some(existing) = table.get(&binding.key).and_then(Weak::upgrade) {
                if !upper && lower_slot.is_some_and(|slot| existing.has_copied_lower_slot(slot)) {
                    None
                } else {
                    Some(existing)
                }
            } else {
                let mut keys = BTreeMap::new();
                keys.insert(binding.key, binding.reservation);
                let identity = Arc::new(OverlayIdentity {
                    fs: Arc::downgrade(fs),
                    inode: fs.allocate_inode(),
                    state: RawSpinLock::new(IdentityState {
                        keys,
                        lower_aliases: LowerAliasState::new_for_file(!upper, initial_lower_nlink),
                    }),
                    retired: AtomicBool::new(false),
                    retirement_notified: AtomicBool::new(false),
                });
                table.insert(binding.key, Arc::downgrade(&identity));
                return (identity, true);
            }
        };
        // Drop the unused native reservation outside the registry lock.
        drop(binding);
        match existing {
            Some(identity) => (identity, true),
            None => (self.create_unindexed(fs), false),
        }
    }

    pub(super) fn create_unindexed(&self, fs: &Arc<OverlayFs>) -> Arc<OverlayIdentity> {
        Arc::new(OverlayIdentity {
            fs: Arc::downgrade(fs),
            inode: fs.allocate_inode(),
            state: RawSpinLock::new(IdentityState {
                keys: BTreeMap::new(),
                lower_aliases: LowerAliasState::default(),
            }),
            retired: AtomicBool::new(false),
            retirement_notified: AtomicBool::new(false),
        })
    }
}

#[derive(Default)]
pub(super) struct InodeOwners(Mutex<BTreeMap<NativeInode, Weak<InodeOwner>>>);

struct InodeState {
    upper: Option<Location>,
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
}

impl InodeOwners {
    fn select(&self, fs: &Arc<OverlayFs>, binding: &OverlayBacking) -> Arc<InodeOwner> {
        let location = binding.selected().expect("leaf has a backing");
        let upper = binding.upper().is_some();
        let key = NativeInode::of(location, upper);
        let lower_slot = (!upper)
            .then(|| LowerSlotBinding::from_location(location))
            .flatten();
        let found = self.0.lock().get(&key).cloned();
        let allow_indexed = if let Some(owner) = found.and_then(|found| found.upgrade()) {
            // The very lower slot that this owner covered may be revealed
            // later, e.g. after an external removal of its copied upper.
            // That fresh binding must not be given the old upper data.
            if upper
                || lower_slot
                    .as_ref()
                    .is_none_or(|slot| !owner.identity.has_copied_lower_slot(&slot.key))
            {
                return owner;
            }
            false
        } else {
            true
        };
        let (identity, registered) = if allow_indexed {
            fs.identities.get_or_create_for_file(
                fs,
                location,
                upper,
                lower_slot.as_ref().map(|slot| &slot.key),
            )
        } else {
            (fs.identities.create_unindexed(fs), false)
        };
        drop(lower_slot);
        let owner = Arc::new(InodeOwner {
            fs: Arc::downgrade(fs),
            identity,
            user_data: RawSpinLock::default(),
            origin: location.clone(),
            origin_is_upper: upper,
            origin_key: registered.then_some(key),
            state: Mutex::new(InodeState {
                upper: upper.then(|| location.clone()),
                installed_key: None,
            }),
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

    pub(super) fn record_upper_link_created(&self, upper: &Location) {
        if let Ok(meta) = upper.metadata() {
            self.identity.record_upper_nlink(meta.nlink);
        }
    }

    /// Updates persistent overlay lifecycle state after one merged namespace
    /// binding (via unlink or rename overwrite) has definitively disappeared.
    ///
    /// Marks the identity for terminal retirement only when zero merged aliases
    /// remain:
    /// - upper-origin identities require `upper.metadata().nlink == 0`;
    /// - lower-origin identities require `upper_nlink == 0` and all lower
    ///   hardlink aliases accounted for by copy-up promotion or lower-slot
    ///   removal (persisted on `OverlayIdentity` across `InodeOwner` eviction).
    ///
    /// Metadata failures are treated as indeterminate and never trigger
    /// premature retirement.
    pub(super) fn record_binding_removed(&self, fs: &OverlayFs, removed_binding: &OverlayBacking) {
        if let OverlayBacking::Lower { selected } = removed_binding
            && let Some(lower_slot) = LowerSlotBinding::from_location(selected)
        {
            self.identity.record_removed_lower_slot(lower_slot);
        }

        let upper_loc = removed_binding.upper().cloned().or_else(|| self.upper());
        let upper_nlink = match upper_loc {
            Some(upper) => match upper.metadata() {
                Ok(meta) => {
                    self.identity.record_upper_nlink(meta.nlink);
                    meta.nlink
                }
                // Backends without orphan storage (such as FAT) report NotFound
                // once their sole directory record has been removed.
                Err(axfs_ng_vfs::VfsError::NotFound) if removed_binding.upper().is_some() => {
                    self.identity.record_upper_nlink(0);
                    0
                }
                Err(_) => return,
            },
            None => {
                self.identity
                    .state
                    .lock_irqsave()
                    .lower_aliases
                    .last_known_upper_nlink
            }
        };

        let (origin_is_lower, cached_initial_nlink, consumed_lower) = {
            let state = self.identity.state.lock_irqsave();
            (
                state.lower_aliases.origin_is_lower,
                state.lower_aliases.initial_nlink,
                state.lower_aliases.consumed_lower_count(),
            )
        };

        let zero_links = if !origin_is_lower {
            upper_nlink == 0
        } else {
            let initial_nlink = match cached_initial_nlink {
                Some(nlink) => nlink,
                None if !self.origin_is_upper => match self.origin.metadata() {
                    Ok(meta) => {
                        self.identity
                            .state
                            .lock_irqsave()
                            .lower_aliases
                            .initial_nlink = Some(meta.nlink);
                        meta.nlink
                    }
                    Err(_) => return,
                },
                None => return,
            };
            upper_nlink == 0 && consumed_lower >= initial_nlink
        };

        if zero_links {
            self.identity.mark_retired_and_detach(fs);
        }
    }

    pub(super) fn copied(
        self: &Arc<Self>,
        fs: &OverlayFs,
        upper: &Location,
        lower: Option<Location>,
    ) {
        let key = NativeInode::of(upper, true);
        let lower_slot = lower.as_ref().and_then(LowerSlotBinding::from_location);
        let upper_nlink = upper.metadata().ok().map(|meta| meta.nlink);
        {
            let mut state = self.state.lock();
            if state.upper.is_none() {
                state.upper = Some(upper.clone());
                state.installed_key = Some(key);
            }
        }
        self.identity.bind_location(fs, upper, true);
        self.identity.record_copy_up(lower_slot, upper_nlink);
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
            if self.identity.claim_retirement_notification() {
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
