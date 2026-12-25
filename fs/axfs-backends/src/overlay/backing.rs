//! Held native bindings and independently shared merged inode owners.

use alloc::{
    collections::{BTreeMap, BTreeSet},
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::any::Any;

use ax_sync::{Mutex, RawSpinLock};
use axfs_ng_vfs::{
    DirEntry, FileExtentMap, FileExtentTarget, FileNode, FileRangeOperation, FilesystemId,
    FilesystemOps, InodeIdentityReservation, InodeIdentityToken, Location, Metadata,
    MetadataUpdate, NamespaceAccess, NodeFlags, NodeOps, NodeType, Reference, RegularFileOps,
    SymlinkOps, TypeMap, VfsResult, WeakDirEntry, XattrOps, XattrSetMode,
};

use super::{
    OverlayFs,
    copy_up::{open_read, open_write},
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

    fn drain_tokens(&mut self, out: &mut Vec<Option<InodeIdentityToken>>) {
        for (_, token) in core::mem::take(&mut self.copied_slots) {
            out.push(token);
        }
        for (_, token) in core::mem::take(&mut self.removed_slots) {
            out.push(token);
        }
    }
}

/// Computes a pure relative path from the overlay's upper root to `location`.
///
/// Holds no `Location`, `DirEntry`, or mount strong references so storing it on
/// `OverlayIdentity` never pins caches or mounts.
pub(super) fn upper_relative_path(fs: &OverlayFs, location: &Location) -> Option<Vec<Arc<str>>> {
    let upper_root = fs.upper_root()?;
    let mut parts = Vec::new();
    let mut current = location.clone();
    loop {
        if current.ptr_eq(&upper_root) {
            parts.reverse();
            return Some(parts);
        }
        let pos = current.position();
        let parent = pos.parent?;
        if pos.name.is_empty() {
            return None;
        }
        parts.push(pos.name);
        current = parent;
    }
}

struct IdentityState {
    keys: BTreeMap<NativeInode, Option<InodeIdentityToken>>,
    lower_aliases: LowerAliasState,
    upper_key: Option<NativeInode>,
    upper_paths: BTreeSet<Vec<Arc<str>>>,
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
        let upper_path = upper.then(|| upper_relative_path(fs, location)).flatten();
        let replaced = {
            let mut table = fs.identities.0.lock_irqsave();
            let mut state = self.state.lock_irqsave();
            if upper {
                state.upper_key = Some(binding.key);
                if state.lower_aliases.origin_is_lower
                    && let Some(path) = upper_path
                {
                    state.upper_paths.insert(path);
                }
            }
            let prev = state.keys.insert(binding.key, binding.reservation);
            table.insert(binding.key, Arc::downgrade(self));
            prev
        };
        // Drop any displaced backing reservation outside both registry locks.
        drop(replaced);
    }

    fn record_upper_location(&self, fs: &OverlayFs, upper: &Location) {
        let key = NativeInode::of(upper, true);
        let path = upper_relative_path(fs, upper);
        let mut state = self.state.lock_irqsave();
        state.upper_key = Some(key);
        if state.lower_aliases.origin_is_lower
            && let Some(path) = path
        {
            state.upper_paths.insert(path);
        }
    }

    fn record_upper_path_moved(
        &self,
        old_path: Option<Vec<Arc<str>>>,
        new_path: Option<Vec<Arc<str>>>,
    ) {
        let mut state = self.state.lock_irqsave();
        if !state.lower_aliases.origin_is_lower {
            return;
        }
        if let Some(old) = old_path {
            state.upper_paths.remove(&old);
        }
        if let Some(new) = new_path {
            state.upper_paths.insert(new);
        }
    }

    fn remove_upper_path(&self, path: Option<Vec<Arc<str>>>) {
        let Some(path) = path else {
            return;
        };
        let mut state = self.state.lock_irqsave();
        state.upper_paths.remove(&path);
    }

    fn recover_upper_location(
        &self,
        fs: &OverlayFs,
        access: NamespaceAccess<'_>,
    ) -> Option<Location> {
        let (expected_key, candidates) = {
            let state = self.state.lock_irqsave();
            let key = state.upper_key?;
            if state.upper_paths.is_empty() {
                return None;
            }
            let paths: Vec<Vec<Arc<str>>> = state.upper_paths.iter().cloned().collect();
            (key, paths)
        };
        let upper_root = fs.upper_root()?;
        let mut stale = Vec::new();
        let mut recovered = None;
        for path in candidates {
            let mut current = upper_root.clone();
            let mut absent = false;
            let mut transient_err = false;
            for segment in &path {
                match lookup_native(access, &current, segment) {
                    Ok(Some(next)) => {
                        access.defer_drop(current);
                        current = next;
                    }
                    Ok(None) => {
                        absent = true;
                        break;
                    }
                    Err(_) => {
                        transient_err = true;
                        break;
                    }
                }
            }
            if !absent && !transient_err && NativeInode::of(&current, true) == expected_key {
                recovered = Some(current);
                break;
            }
            access.defer_drop(current);
            if !transient_err {
                stale.push(path);
            }
        }
        if !stale.is_empty() {
            let mut state = self.state.lock_irqsave();
            for path in stale {
                state.upper_paths.remove(&path);
            }
        }
        recovered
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
        let mut state = self.state.lock_irqsave();
        state.lower_aliases.last_known_upper_nlink = upper_nlink;
        if upper_nlink == 0 {
            state.upper_paths.clear();
        }
    }

    fn last_known_upper_nlink(&self) -> u64 {
        self.state
            .lock_irqsave()
            .lower_aliases
            .last_known_upper_nlink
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

    pub(super) fn mark_retired_and_detach(&self, fs: &OverlayFs) {
        let detached_tokens = {
            let mut table = fs.identities.0.lock_irqsave();
            let mut state = self.state.lock_irqsave();
            if state.retired {
                return;
            }
            state.retired = true;
            state.upper_key = None;
            state.upper_paths.clear();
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
                        upper_key: None,
                        upper_paths: BTreeSet::new(),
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
                        upper_key: upper.then_some(key),
                        upper_paths: BTreeSet::new(),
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
                upper_key: None,
                upper_paths: BTreeSet::new(),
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
    user_data: RawSpinLock<TypeMap>,
    origin: Location,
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
    ) -> Arc<InodeOwner> {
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
        if upper {
            identity.record_upper_location(fs, location);
        }

        if registered {
            let existing = { self.0.lock().get(&identity.inode()).and_then(Weak::upgrade) };
            if let Some(owner) = existing {
                if upper {
                    owner.attach_upper(location);
                }
                return owner;
            }
        }

        // Recover an already promoted upper backing via pure metadata outside
        // the owner registry lock so lookup order (`lower` before `upper`)
        // still preserves data consistency without pinning `Location` in watches.
        let recovered_upper = if !upper && registered {
            identity.recover_upper_location(fs, access)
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
            return owner;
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
            origin: location.clone(),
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

    fn attach_upper(&self, upper: &Location) {
        let mut state = self.state.lock();
        if state.upper.is_none() {
            state.upper = Some(upper.clone());
        }
    }

    pub(super) fn retain_identity(&self) -> InodeIdentityToken {
        InodeIdentityToken::new(self.identity.clone())
    }

    pub(super) fn record_upper_link_created(&self, fs: &OverlayFs, installed_upper: &Location) {
        self.identity.record_upper_location(fs, installed_upper);
        if let Ok(meta) = installed_upper.metadata() {
            self.identity.record_upper_nlink(meta.nlink);
        }
    }

    pub(super) fn record_upper_renamed(
        &self,
        fs: &OverlayFs,
        old_path: Option<Vec<Arc<str>>>,
        new_upper: &Location,
    ) {
        let new_path = upper_relative_path(fs, new_upper);
        self.identity.record_upper_path_moved(old_path, new_path);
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
    pub(super) fn record_binding_removed(
        &self,
        fs: &OverlayFs,
        removed_binding: &OverlayBacking,
        removed_upper_path: Option<Vec<Arc<str>>>,
    ) {
        match removed_binding {
            OverlayBacking::Lower { selected } => {
                if let Some(lower_slot) = LowerSlotBinding::from_location(selected) {
                    self.identity.record_removed_lower_slot(lower_slot);
                }
            }
            OverlayBacking::Upper { selected } => {
                self.identity.remove_upper_path(
                    removed_upper_path.or_else(|| upper_relative_path(fs, selected)),
                );
            }
            OverlayBacking::Directory { .. } => {}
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
                Err(axfs_ng_vfs::VfsError::NotFound)
                    if removed_binding.upper().is_some()
                        || self.identity.last_known_upper_nlink() == 0 =>
                {
                    self.identity.record_upper_nlink(0);
                    0
                }
                Err(_) => return,
            },
            None => self.identity.last_known_upper_nlink(),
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
        let lower_slot = lower.as_ref().and_then(LowerSlotBinding::from_location);
        let upper_nlink = upper.metadata().ok().map(|meta| meta.nlink);
        self.attach_upper(upper);
        self.identity.bind_location(fs, upper, true);
        self.identity.record_copy_up(lower_slot, upper_nlink);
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
        let owner = fs.owners.select(fs, access, &binding);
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
