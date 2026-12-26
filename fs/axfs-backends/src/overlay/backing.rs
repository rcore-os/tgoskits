//! Held native bindings and independently shared merged inode owners.

use alloc::{
    collections::BTreeMap,
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::any::Any;

use ax_sync::{Mutex, RawSpinLock};
use axfs_ng_vfs::{
    DirEntry, FileExtentMap, FileExtentTarget, FileNode, FileRangeOperation, FilesystemId,
    FilesystemOps, InodeIdentityReservation, InodeIdentityToken, InodeLock, Location, Metadata,
    MetadataUpdate, NamespaceAccess, NamespaceWrite, NodeFlags, NodeOps, NodeType, Reference,
    RegularFileOps, SymlinkOps, TypeMap, VfsError, VfsResult, WeakDirEntry, XattrOps, XattrSetMode,
};

use super::{
    OverlayFs,
    copy_up::{apply_upper_metadata_raw, open_read, open_write},
    directory::lookup_native,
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

    fn visible_upper_nlink(native_upper_nlink: u64, has_private_backing: bool) -> u64 {
        native_upper_nlink.saturating_sub(u64::from(has_private_backing))
    }

    fn remaining_lower_count(&self, fallback_initial: Option<u64>) -> u64 {
        if !self.origin_is_lower {
            return 0;
        }
        let initial = self.initial_nlink.or(fallback_initial).unwrap_or(0);
        initial.saturating_sub(self.consumed_lower_count())
    }

    fn logical_nlink(&self, native_nlink: u64, has_upper: bool, has_private_backing: bool) -> u64 {
        if has_upper {
            Self::visible_upper_nlink(native_nlink, has_private_backing)
                .saturating_add(self.remaining_lower_count(None))
        } else if self.origin_is_lower {
            self.remaining_lower_count(Some(native_nlink))
        } else {
            native_nlink
        }
    }

    fn has_pending_lower_accounting(&self) -> bool {
        if !self.origin_is_lower {
            return false;
        }
        let consumed = self.consumed_lower_count();
        if consumed == 0 {
            return false;
        }
        match self.initial_nlink {
            Some(initial) => consumed < initial,
            None => true,
        }
    }

    fn needs_private_backing(&self, initial_nlink: u64, lower_slot: Option<&LowerSlotKey>) -> bool {
        if !self.origin_is_lower {
            return false;
        }
        let consumed = self.consumed_lower_count();
        let additional = lower_slot.map_or(0, |key| {
            u64::from(!self.copied_slots.contains_key(key) && !self.removed_slots.contains_key(key))
        });
        consumed.saturating_add(additional) < initial_nlink
    }

    fn is_zero_links(&self, visible_upper_nlink: u64) -> Option<bool> {
        if !self.origin_is_lower {
            return Some(visible_upper_nlink == 0);
        }
        let initial_nlink = self.initial_nlink?;
        Some(visible_upper_nlink == 0 && self.consumed_lower_count() >= initial_nlink)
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

/// Pure metadata locator for an overlay-owned stable private backing link
/// inside `OverlayFs::work_dir`.
///
/// Created only when a multi-link lower-origin file is promoted to upper while
/// unpromoted lower hardlink peers remain. Holds no `Location`, `DirEntry`,
/// `Mountpoint`, or `InodeOwner` strong references, and is unaffected by
/// visible renames, parent directory moves, visible upper unlinks, or cache
/// eviction.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct PrivateBackingLocator {
    pub(super) work_name: Arc<str>,
    pub(super) upper_key: NativeInode,
}

struct IdentityState {
    keys: BTreeMap<NativeInode, Option<InodeIdentityToken>>,
    lower_aliases: LowerAliasState,
    private_backing: Option<PrivateBackingLocator>,
    retired: bool,
    retirement_notified: bool,
    live_owners: usize,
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

    fn has_private_backing(&self) -> bool {
        self.state.lock_irqsave().private_backing.is_some()
    }

    pub(super) fn private_backing_locator(&self) -> Option<PrivateBackingLocator> {
        self.state.lock_irqsave().private_backing.clone()
    }

    pub(super) fn needs_mount_retention(&self) -> bool {
        let state = self.state.lock_irqsave();
        if state.retired {
            return false;
        }
        state.private_backing.is_some() || state.lower_aliases.has_pending_lower_accounting()
    }

    fn install_private_backing(
        &self,
        locator: PrivateBackingLocator,
    ) -> Result<(), PrivateBackingLocator> {
        let mut state = self.state.lock_irqsave();
        if state.private_backing.is_none() && !state.retired {
            state.private_backing = Some(locator);
            Ok(())
        } else {
            Err(locator)
        }
    }

    /// Resolves the overlay-owned private upper backing from `work_dir` and
    /// verifies its `NativeInode`.
    ///
    /// Returns:
    /// - `Ok(None)` if this identity does not use a private backing link;
    /// - `Ok(Some(location))` if the private backing link matches `upper_key`;
    /// - `Err(VfsError::Io)` if the promoted backing link is missing or points
    ///   to an unexpected native inode (never silently falls back to lower).
    fn recover_private_backing(
        &self,
        fs: &OverlayFs,
        access: NamespaceAccess<'_>,
    ) -> VfsResult<Option<Location>> {
        let locator = {
            let state = self.state.lock_irqsave();
            if state.retired {
                return Ok(None);
            }
            match &state.private_backing {
                Some(locator) => locator.clone(),
                None => return Ok(None),
            }
        };
        let work_dir = fs.work_dir.as_ref().ok_or(VfsError::Io)?;
        let Some(found) = lookup_native(access, work_dir, &locator.work_name)? else {
            return Err(VfsError::Io);
        };
        if NativeInode::of(&found, true) != locator.upper_key {
            access.defer_drop(found);
            return Err(VfsError::Io);
        }
        Ok(Some(found))
    }

    fn needs_private_backing_on_copy_up(&self, lower: &Location) -> VfsResult<bool> {
        let lower_slot = LowerSlotBinding::from_location(lower);
        let initial_nlink = {
            let state = self.state.lock_irqsave();
            if !state.lower_aliases.origin_is_lower || state.private_backing.is_some() {
                drop(state);
                drop(lower_slot);
                return Ok(false);
            }
            state.lower_aliases.initial_nlink
        };
        let initial_nlink = match initial_nlink {
            Some(nlink) => nlink,
            None => {
                let nlink = lower.metadata()?.nlink;
                self.state.lock_irqsave().lower_aliases.initial_nlink = Some(nlink);
                nlink
            }
        };
        let need = {
            let state = self.state.lock_irqsave();
            if state.private_backing.is_some() {
                false
            } else {
                state
                    .lower_aliases
                    .needs_private_backing(initial_nlink, lower_slot.as_ref().map(|s| &s.key))
            }
        };
        drop(lower_slot);
        Ok(need)
    }

    fn record_copy_up(
        &self,
        lower_slot: Option<LowerSlotBinding>,
        visible_upper_nlink: Option<u64>,
    ) {
        let replaced = {
            let mut state = self.state.lock_irqsave();
            if let Some(nlink) = visible_upper_nlink {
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

    fn record_upper_nlink(&self, visible_upper_nlink: u64) {
        self.state
            .lock_irqsave()
            .lower_aliases
            .last_known_upper_nlink = visible_upper_nlink;
    }

    fn last_known_upper_nlink(&self) -> u64 {
        self.state
            .lock_irqsave()
            .lower_aliases
            .last_known_upper_nlink
    }

    fn logical_nlink(&self, native_nlink: u64, has_upper: bool) -> u64 {
        let state = self.state.lock_irqsave();
        if state.retired {
            return 0;
        }
        let has_private = state.private_backing.is_some();
        state
            .lower_aliases
            .logical_nlink(native_nlink, has_upper, has_private)
    }

    fn has_copied_lower_slot(&self, slot: &LowerSlotKey) -> bool {
        self.state
            .lock_irqsave()
            .lower_aliases
            .has_copied_slot(slot)
    }

    pub(super) fn register_live_owner(&self) {
        let mut state = self.state.lock_irqsave();
        state.live_owners = state
            .live_owners
            .checked_add(1)
            .expect("overlay live owner count overflow");
    }

    pub(super) fn unregister_live_owner_and_claim_retirement(&self) -> bool {
        let mut state = self.state.lock_irqsave();
        state.live_owners = state
            .live_owners
            .checked_sub(1)
            .expect("overlay live owner count underflow");
        if state.live_owners == 0 && state.retired && !state.retirement_notified {
            state.retirement_notified = true;
            true
        } else {
            false
        }
    }

    pub(super) fn mark_retired_and_detach(&self, fs: &OverlayFs) -> Option<PrivateBackingLocator> {
        let (detached_tokens, private_backing) = {
            let mut table = fs.identities.0.lock_irqsave();
            let mut state = self.state.lock_irqsave();
            if state.retired {
                return None;
            }
            state.retired = true;
            let private_backing = state.private_backing.take();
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
            (tokens, private_backing)
        };
        // Release backing identity tokens outside all overlay registry locks.
        drop(detached_tokens);
        private_backing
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

enum IdentityLookup {
    Existing(Arc<OverlayIdentity>),
    Rejected(Arc<OverlayIdentity>),
    Created(Arc<OverlayIdentity>),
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
        let key = binding.key;
        let mut unused_reservation = binding.reservation;
        let identity = {
            let mut table = self.0.lock_irqsave();
            if let Some(existing) = table.get(&key).and_then(Weak::upgrade) {
                existing
            } else {
                let mut keys = BTreeMap::new();
                keys.insert(key, unused_reservation.take());
                let identity = Arc::new(OverlayIdentity {
                    fs: Arc::downgrade(fs),
                    inode: fs.allocate_inode(),
                    state: RawSpinLock::new(IdentityState {
                        keys,
                        lower_aliases: LowerAliasState::default(),
                        private_backing: None,
                        retired: false,
                        retirement_notified: false,
                        live_owners: 0,
                    }),
                });
                table.insert(key, Arc::downgrade(&identity));
                identity
            }
        };
        // Drop any unused native reservation outside the registry lock.
        drop(unused_reservation);
        identity
    }

    fn get_or_create_for_file(
        &self,
        fs: &Arc<OverlayFs>,
        location: &Location,
        upper: bool,
        lower_slot: Option<&LowerSlotKey>,
    ) -> (Arc<OverlayIdentity>, bool) {
        let binding = NativeKeyBinding::from_location(location, upper);
        let key = binding.key;
        let mut unused_reservation = binding.reservation;
        let initial_lower_nlink = (!upper)
            .then(|| location.metadata().ok().map(|meta| meta.nlink))
            .flatten();
        let lookup = {
            let mut table = self.0.lock_irqsave();
            if let Some(existing) = table.get(&key).and_then(Weak::upgrade) {
                if !upper && lower_slot.is_some_and(|slot| existing.has_copied_lower_slot(slot)) {
                    // Move `existing` out of the spinlock scope before dropping
                    // it; dropping the last strong Arc would re-enter
                    // `identities.0` via `OverlayIdentity::drop`.
                    IdentityLookup::Rejected(existing)
                } else {
                    IdentityLookup::Existing(existing)
                }
            } else {
                let mut keys = BTreeMap::new();
                keys.insert(key, unused_reservation.take());
                let identity = Arc::new(OverlayIdentity {
                    fs: Arc::downgrade(fs),
                    inode: fs.allocate_inode(),
                    state: RawSpinLock::new(IdentityState {
                        keys,
                        lower_aliases: LowerAliasState::new_for_file(!upper, initial_lower_nlink),
                        private_backing: None,
                        retired: false,
                        retirement_notified: false,
                        live_owners: 0,
                    }),
                });
                table.insert(key, Arc::downgrade(&identity));
                IdentityLookup::Created(identity)
            }
        };
        // Drop any unused native reservation outside the registry lock.
        drop(unused_reservation);
        match lookup {
            IdentityLookup::Existing(identity) | IdentityLookup::Created(identity) => {
                (identity, true)
            }
            IdentityLookup::Rejected(rejected) => {
                #[cfg(all(test, feature = "host-test"))]
                fs.run_identity_rejected_drop_hook();
                drop(rejected);
                (self.create_unindexed(fs), false)
            }
        }
    }

    pub(super) fn create_unindexed(&self, fs: &Arc<OverlayFs>) -> Arc<OverlayIdentity> {
        Arc::new(OverlayIdentity {
            fs: Arc::downgrade(fs),
            inode: fs.allocate_inode(),
            state: RawSpinLock::new(IdentityState {
                keys: BTreeMap::new(),
                lower_aliases: LowerAliasState::default(),
                private_backing: None,
                retired: false,
                retirement_notified: false,
                live_owners: 0,
            }),
        })
    }
}

/// Unique live `InodeOwner` registry keyed by merged overlay inode ID.
///
/// `IdentityRegistry` maps native lower/upper keys to a single `OverlayIdentity`,
/// while `InodeOwners` ensures all aliases belonging to the same live identity
/// share one `InodeOwner` and one terminal retirement point.
#[derive(Default)]
pub(super) struct InodeOwners(Mutex<BTreeMap<u64, Weak<InodeOwner>>>);

struct InodeState {
    upper: Option<Location>,
}

pub(super) struct InodeOwner {
    fs: Weak<OverlayFs>,
    identity: Arc<OverlayIdentity>,
    pub(super) user_data: RawSpinLock<TypeMap>,
    pub(super) metadata_lock: InodeLock,
    origin: Option<Location>,
    origin_is_upper: bool,
    registered: bool,
    state: Mutex<InodeState>,
}

impl InodeOwners {
    fn select(
        &self,
        fs: &Arc<OverlayFs>,
        access: NamespaceAccess<'_>,
        binding: &OverlayBacking,
    ) -> VfsResult<Arc<InodeOwner>> {
        let location = binding.selected().expect("leaf has a backing");
        let upper = binding.upper().is_some();
        let lower_slot = (!upper)
            .then(|| LowerSlotBinding::from_location(location))
            .flatten();
        let (identity, registered) = fs.identities.get_or_create_for_file(
            fs,
            location,
            upper,
            lower_slot.as_ref().map(|slot| &slot.key),
        );
        drop(lower_slot);

        if registered {
            let existing = { self.0.lock().get(&identity.inode()).and_then(Weak::upgrade) };
            if let Some(owner) = existing {
                if upper {
                    owner.attach_upper(location);
                }
                return Ok(owner);
            }
        }

        // Recover an already promoted upper backing from the overlay-owned
        // private work_dir locator outside all registry locks. If a promoted
        // identity's private backing is missing or mismatched, propagate the
        // error rather than silently falling back to stale lower data.
        let recovered_upper = if !upper && registered {
            identity.recover_private_backing(fs, access)?
        } else {
            None
        };

        let mut owners = self.0.lock();
        if registered && let Some(owner) = owners.get(&identity.inode()).and_then(Weak::upgrade) {
            drop(owners);
            if upper {
                owner.attach_upper(location);
            } else if let Some(recovered) = recovered_upper {
                owner.attach_upper(&recovered);
                access.defer_drop(recovered);
            }
            return Ok(owner);
        }

        let initial_upper = if upper {
            Some(location.clone())
        } else {
            recovered_upper
        };
        identity.register_live_owner();
        let owner = Arc::new(InodeOwner {
            fs: Arc::downgrade(fs),
            identity,
            user_data: RawSpinLock::default(),
            metadata_lock: InodeLock::new(),
            origin: Some(location.clone()),
            origin_is_upper: upper,
            registered,
            state: Mutex::new(InodeState {
                upper: initial_upper,
            }),
        });
        if registered {
            owners.insert(owner.identity.inode(), Arc::downgrade(&owner));
        }
        drop(owners);
        Ok(owner)
    }

    pub(super) fn select_dir(
        &self,
        fs: &Arc<OverlayFs>,
        upper: Option<&Location>,
        lowers: &[Location],
    ) -> Arc<InodeOwner> {
        let (identity, registered, origin, origin_is_upper) = if let Some(upper) = upper {
            (
                fs.identities.get_or_create_for_dir(fs, upper, true),
                true,
                Some(upper.clone()),
                true,
            )
        } else if let Some(lower) = lowers.first() {
            (
                fs.identities.get_or_create_for_dir(fs, lower, false),
                true,
                Some(lower.clone()),
                false,
            )
        } else {
            (fs.identities.create_unindexed(fs), false, None, false)
        };

        let mut owners = self.0.lock();
        if registered && let Some(owner) = owners.get(&identity.inode()).and_then(Weak::upgrade) {
            drop(owners);
            if let Some(upper) = upper {
                owner.attach_upper(upper);
            }
            return owner;
        }

        identity.register_live_owner();
        let owner = Arc::new(InodeOwner {
            fs: Arc::downgrade(fs),
            identity,
            user_data: RawSpinLock::default(),
            metadata_lock: InodeLock::new(),
            origin,
            origin_is_upper,
            registered,
            state: Mutex::new(InodeState {
                upper: upper.cloned(),
            }),
        });
        if registered {
            owners.insert(owner.identity.inode(), Arc::downgrade(&owner));
        }
        drop(owners);
        owner
    }
}

impl InodeOwner {
    pub(super) fn inode(&self) -> u64 {
        self.identity.inode()
    }

    fn current(&self) -> Location {
        self.upper()
            .unwrap_or_else(|| self.origin.clone().expect("file owner has origin"))
    }

    pub(super) fn mark_dir_removed(&self, fs: &OverlayFs) {
        let _ = self.identity.mark_retired_and_detach(fs);
    }

    pub(super) fn upper(&self) -> Option<Location> {
        self.state.lock().upper.clone()
    }

    fn attach_upper(&self, upper: &Location) {
        let mut state = self.state.lock();
        if state.upper.is_none() {
            state.upper = Some(upper.clone());
        }
    }

    pub(super) fn retain_identity(&self) -> InodeIdentityToken {
        InodeIdentityToken::new(self.identity.clone())
    }

    pub(super) fn needs_private_backing_on_copy_up(&self, lower: &Location) -> VfsResult<bool> {
        self.identity.needs_private_backing_on_copy_up(lower)
    }

    pub(super) fn record_upper_link_created(&self, installed_upper: &Location) {
        let has_private = self.identity.has_private_backing();
        if let Ok(meta) = installed_upper.metadata() {
            self.identity
                .record_upper_nlink(LowerAliasState::visible_upper_nlink(
                    meta.nlink,
                    has_private,
                ));
        }
    }

    /// Updates persistent overlay lifecycle state after one merged namespace
    /// binding (via unlink or rename overwrite) has definitively disappeared.
    ///
    /// Marks the identity for terminal retirement only when zero merged aliases
    /// remain:
    /// - upper-origin identities require visible `upper.metadata().nlink == 0`;
    /// - lower-origin identities require visible `upper_nlink == 0` (excluding
    ///   any overlay-owned private backing link in `work_dir`) and all lower
    ///   hardlink aliases accounted for by copy-up promotion or lower-slot
    ///   removal (persisted on `OverlayIdentity` across `InodeOwner` eviction).
    ///
    /// Metadata failures are treated as indeterminate and never trigger
    /// premature retirement.
    pub(super) fn record_binding_removed(
        &self,
        txn: &mut NamespaceWrite<'_>,
        fs: &OverlayFs,
        removed_binding: &OverlayBacking,
    ) {
        if let OverlayBacking::Lower { selected } = removed_binding
            && let Some(lower_slot) = LowerSlotBinding::from_location(selected)
        {
            self.identity.record_removed_lower_slot(lower_slot);
        }

        let has_private = self.identity.has_private_backing();
        let upper_loc = removed_binding.upper().cloned().or_else(|| self.upper());
        let visible_upper_nlink = match upper_loc {
            Some(upper) => match upper.metadata() {
                Ok(meta) => {
                    let visible = LowerAliasState::visible_upper_nlink(meta.nlink, has_private);
                    self.identity.record_upper_nlink(visible);
                    visible
                }
                // Backends without orphan storage (such as FAT) report NotFound
                // once their sole directory record has been removed.
                Err(VfsError::NotFound)
                    if removed_binding.upper().is_some()
                        || self.identity.last_known_upper_nlink() == 0 =>
                {
                    self.identity.record_upper_nlink(0);
                    0
                }
                Err(_) => {
                    fs.sync_retained_identity(&self.identity);
                    return;
                }
            },
            None => self.identity.last_known_upper_nlink(),
        };

        let zero_links = {
            let initial_known = self
                .identity
                .state
                .lock_irqsave()
                .lower_aliases
                .is_zero_links(visible_upper_nlink);
            match initial_known {
                Some(zero) => zero,
                None if !self.origin_is_upper => match self.origin.as_ref().map(Location::metadata)
                {
                    Some(Ok(meta)) => {
                        let mut state = self.identity.state.lock_irqsave();
                        state.lower_aliases.initial_nlink = Some(meta.nlink);
                        state
                            .lower_aliases
                            .is_zero_links(visible_upper_nlink)
                            .unwrap_or(false)
                    }
                    Some(Err(_)) | None => {
                        fs.sync_retained_identity(&self.identity);
                        return;
                    }
                },
                None => {
                    fs.sync_retained_identity(&self.identity);
                    return;
                }
            }
        };

        if zero_links {
            let private_backing = self.identity.mark_retired_and_detach(fs);
            fs.transition_retired_binding(&self.identity, private_backing.clone());
            if let Some(locator) = private_backing {
                fs.remove_private_backing_in(txn, self.identity.inode(), &locator);
            }
        } else {
            fs.sync_retained_identity(&self.identity);
        }
    }

    pub(super) fn copied(
        self: &Arc<Self>,
        txn: &mut NamespaceWrite<'_>,
        fs: &OverlayFs,
        upper: &Location,
        lower: Option<Location>,
        private_backing: Option<PrivateBackingLocator>,
    ) {
        let lower_slot = lower.as_ref().and_then(LowerSlotBinding::from_location);
        if let Some(locator) = private_backing
            && let Err(unused) = self.identity.install_private_backing(locator)
        {
            let cleanup_id = fs.register_cleanup_pending(unused.clone());
            fs.remove_private_backing_in(txn, cleanup_id, &unused);
        }
        let has_private = self.identity.has_private_backing();
        let visible_upper_nlink = upper
            .metadata()
            .ok()
            .map(|meta| LowerAliasState::visible_upper_nlink(meta.nlink, has_private));
        self.attach_upper(upper);
        self.identity.bind_location(fs, upper, true);
        self.identity
            .record_copy_up(lower_slot, visible_upper_nlink);
        fs.sync_retained_identity(&self.identity);
    }
}

impl Drop for InodeOwner {
    fn drop(&mut self) {
        let fs = self.fs.upgrade();
        if let Some(fs) = &fs
            && self.registered
        {
            let mut owners = fs.owners.0.lock();
            if owners
                .get(&self.identity.inode())
                .is_some_and(|owner| core::ptr::eq(owner.as_ptr(), self))
            {
                owners.remove(&self.identity.inode());
            }
        }
        let should_notify = self.identity.unregister_live_owner_and_claim_retirement();
        if should_notify && let Some(fs) = fs {
            fs.notify_inode_retired(self.identity.inode());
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
        access: NamespaceAccess<'_>,
        binding: OverlayBacking,
        reference: Reference,
    ) -> VfsResult<DirEntry> {
        let kind = binding.selected().expect("leaf has a backing").node_type();
        let owner = fs.owners.select(fs, access, &binding)?;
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
        let has_upper = self.owner.upper().is_some();
        metadata.nlink = self.owner.identity.logical_nlink(metadata.nlink, has_upper);
        Ok(metadata)
    }

    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()> {
        apply_upper_metadata_raw(&self.ensure_upper()?, update)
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

    fn metadata_lock(&self) -> Option<&InodeLock> {
        Some(&self.owner.metadata_lock)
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
