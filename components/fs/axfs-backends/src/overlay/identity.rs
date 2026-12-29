//! Pure overlay inode identities and weak native-key indexing.
//!
//! `OverlayIdentity` holds no `Location`, `DirEntry`, `InodeOwner`, or strong
//! `OverlayFs` reference. Explicit retirement and `Drop` share one pointer-
//! verified table detach helper; `Drop` performs no VFS I/O and never emits
//! retirement notifications.

use alloc::{
    collections::BTreeMap,
    sync::{Arc, Weak},
    vec::Vec,
};

use ax_sync::RawSpinLock;
use axfs_ng_vfs::{
    FilesystemId, InodeIdentityReservation, InodeIdentityToken, Location, NamespaceAccess,
    VfsError, VfsResult,
};

use super::{
    OverlayFs, PrivateBackingStatus,
    alias::{LowerAliasState, LowerSlotBinding, LowerSlotKey},
};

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

/// Pure metadata locator for an overlay-owned stable private backing link
/// inside `OverlayFs::work_dir`.
///
/// Created only when a multi-link lower-origin file is promoted to upper while
/// unpromoted lower hardlink peers remain. Holds no `Location`, `DirEntry`,
/// `Mountpoint`, or `InodeOwner` strong references (only the backing's
/// lightweight `InodeIdentityToken` reservation so slab-backed upper layers
/// such as ramfs/FAT cannot recycle `upper_key` while cleanup is pending), and
/// is unaffected by visible renames, parent directory moves, visible upper
/// unlinks, or cache eviction.
#[derive(Clone)]
pub(super) struct PrivateBackingLocator {
    pub(super) work_name: Arc<str>,
    pub(super) upper_key: NativeInode,
    _upper_reservation: Option<Arc<InodeIdentityToken>>,
}

impl PrivateBackingLocator {
    pub(super) fn new(work_name: impl Into<Arc<str>>, upper: &Location) -> Self {
        Self {
            work_name: work_name.into(),
            upper_key: NativeInode::of(upper, true),
            _upper_reservation: upper.entry().retain_inode_identity().map(Arc::new),
        }
    }
}

impl PartialEq for PrivateBackingLocator {
    fn eq(&self, other: &Self) -> bool {
        self.work_name == other.work_name && self.upper_key == other.upper_key
    }
}

impl Eq for PrivateBackingLocator {}

#[derive(Clone, PartialEq, Eq)]
struct PrivateBackingState {
    /// Locator required for cache-eviction recovery (fail-closed) and verified
    /// cleanup. Retained even after absence/replacement so recovery never falls
    /// back to stale lower data.
    locator: PrivateBackingLocator,
    /// Whether `work_dir/<work_name>` is currently believed or verified to
    /// point to `locator.upper_key` and therefore contributes 1 hidden link to
    /// the native upper inode's `nlink`.
    link_present: bool,
    /// Odd `VfsDomain::namespace_epoch` of the active `NamespaceWrite` in
    /// which `link_present` was most recently verified, allowing later steps
    /// in the same write transaction to reuse the verified result without
    /// redundant `work_dir` lookups.
    verified_write_epoch: Option<u64>,
}

fn active_write_epoch(fs: &OverlayFs) -> Option<u64> {
    let epoch = fs.domain.namespace_epoch();
    (epoch & 1 == 1).then_some(epoch)
}

struct IdentityState {
    keys: BTreeMap<NativeInode, Option<InodeIdentityToken>>,
    lower_aliases: LowerAliasState,
    private_backing: Option<PrivateBackingState>,
    retired: bool,
    retirement_notified: bool,
    live_owners: usize,
}

/// Pure identity reservation for a merged overlay node (file or directory).
pub(super) struct OverlayIdentity {
    fs: Weak<OverlayFs>,
    inode: u64,
    state: RawSpinLock<IdentityState>,
}

impl InodeIdentityReservation for OverlayIdentity {}

impl OverlayIdentity {
    fn new(
        fs: &Arc<OverlayFs>,
        keys: BTreeMap<NativeInode, Option<InodeIdentityToken>>,
        lower_aliases: LowerAliasState,
    ) -> Arc<Self> {
        Arc::new(Self {
            fs: Arc::downgrade(fs),
            inode: fs.allocate_inode(),
            state: RawSpinLock::new_initialized(IdentityState {
                keys,
                lower_aliases,
                private_backing: None,
                retired: false,
                retirement_notified: false,
                live_owners: 0,
            }),
        })
    }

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

    pub(super) fn has_private_backing_locator(&self) -> bool {
        self.state.lock_irqsave().private_backing.is_some()
    }

    pub(super) fn private_backing_locator(&self) -> Option<PrivateBackingLocator> {
        self.state
            .lock_irqsave()
            .private_backing
            .as_ref()
            .map(|backing| backing.locator.clone())
    }

    pub(super) fn needs_mount_retention(&self) -> bool {
        let state = self.state.lock_irqsave();
        if state.retired {
            return false;
        }
        state.private_backing.is_some() || state.lower_aliases.has_pending_lower_accounting()
    }

    pub(super) fn install_private_backing(
        &self,
        fs: &OverlayFs,
        locator: PrivateBackingLocator,
    ) -> Result<(), PrivateBackingLocator> {
        let write_epoch = active_write_epoch(fs);
        let mut state = self.state.lock_irqsave();
        if state.private_backing.is_none() && !state.retired {
            state.private_backing = Some(PrivateBackingState {
                locator,
                link_present: true,
                verified_write_epoch: write_epoch,
            });
            Ok(())
        } else {
            Err(locator)
        }
    }

    fn set_private_backing_link_present(
        &self,
        expected: &PrivateBackingLocator,
        present: bool,
        write_epoch: Option<u64>,
    ) {
        let mut state = self.state.lock_irqsave();
        if let Some(backing) = state.private_backing.as_mut()
            && backing.locator == *expected
        {
            backing.link_present = present;
            backing.verified_write_epoch = write_epoch;
        }
    }

    /// Verifies inside the caller's namespace transaction (and outside all
    /// overlay table locks) whether the recorded `work_dir` private backing
    /// link still points to `locator.upper_key`.
    ///
    /// Reuses a verification already completed within the same active
    /// `NamespaceWrite` transaction. Updates `link_present` when confirmed
    /// matching, absent, or replaced, while keeping `locator` intact so
    /// recovery never falls back to lower. Lookup errors leave state unchanged
    /// and are propagated to the caller.
    pub(super) fn verify_private_backing_in(
        &self,
        fs: &OverlayFs,
        access: NamespaceAccess<'_>,
    ) -> VfsResult<bool> {
        let write_epoch = active_write_epoch(fs);
        let locator = {
            let state = self.state.lock_irqsave();
            if state.retired {
                return Ok(false);
            }
            match &state.private_backing {
                Some(backing) => {
                    if let Some(epoch) = write_epoch
                        && backing.verified_write_epoch == Some(epoch)
                    {
                        return Ok(backing.link_present);
                    }
                    backing.locator.clone()
                }
                None => return Ok(false),
            }
        };
        let status = fs.inspect_private_backing_in(access, &locator)?;
        let present = matches!(status, PrivateBackingStatus::Matching);
        self.set_private_backing_link_present(&locator, present, write_epoch);
        Ok(present)
    }

    /// Resolves the overlay-owned private upper backing from `work_dir` and
    /// verifies its `NativeInode`.
    ///
    /// Returns `Err(VfsError::Io)` if the promoted backing link is missing or
    /// points to an unexpected native inode (never silently falls back to lower).
    pub(super) fn recover_private_backing(
        &self,
        fs: &OverlayFs,
        access: NamespaceAccess<'_>,
    ) -> VfsResult<Option<Location>> {
        let write_epoch = active_write_epoch(fs);
        let locator = {
            let state = self.state.lock_irqsave();
            if state.retired {
                return Ok(None);
            }
            match &state.private_backing {
                Some(backing) => backing.locator.clone(),
                None => return Ok(None),
            }
        };
        let work_dir = fs.work_dir.as_ref().ok_or(VfsError::Io)?;
        let found = match fs.lookup_private_backing_for_verify(access, work_dir, &locator.work_name)
        {
            Ok(Some(found)) => found,
            Ok(None) | Err(VfsError::NotFound) => {
                self.set_private_backing_link_present(&locator, false, write_epoch);
                return Err(VfsError::Io);
            }
            Err(error) => return Err(error),
        };
        if NativeInode::of(&found, true) != locator.upper_key {
            access.defer_drop(found);
            self.set_private_backing_link_present(&locator, false, write_epoch);
            return Err(VfsError::Io);
        }
        self.set_private_backing_link_present(&locator, true, write_epoch);
        Ok(Some(found))
    }

    pub(super) fn needs_private_backing_on_copy_up(&self, lower: &Location) -> VfsResult<bool> {
        let lower_slot = LowerSlotBinding::from_location(lower);
        let initial_nlink = {
            let state = self.state.lock_irqsave();
            if !state.lower_aliases.origin_is_lower() || state.private_backing.is_some() {
                drop(state);
                drop(lower_slot);
                return Ok(false);
            }
            state.lower_aliases.initial_nlink()
        };
        let initial_nlink = match initial_nlink {
            Some(nlink) => nlink,
            None => {
                let nlink = lower.metadata()?.nlink;
                self.state
                    .lock_irqsave()
                    .lower_aliases
                    .set_initial_nlink(nlink);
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

    pub(super) fn record_copy_up(
        &self,
        lower_slot: Option<LowerSlotBinding>,
        visible_upper_nlink: Option<u64>,
    ) {
        let replaced = self
            .state
            .lock_irqsave()
            .lower_aliases
            .record_copied(lower_slot, visible_upper_nlink);
        drop(replaced);
    }

    pub(super) fn needs_initial_lower_nlink(&self) -> bool {
        self.state
            .lock_irqsave()
            .lower_aliases
            .needs_initial_nlink()
    }

    pub(super) fn apply_prepared_removal(
        &self,
        lower_slot: Option<LowerSlotBinding>,
        initial_lower_nlink: Option<u64>,
        post_visible_upper_nlink: u64,
    ) -> bool {
        let (replaced, zero_links) = self.state.lock_irqsave().lower_aliases.record_removal(
            lower_slot,
            initial_lower_nlink,
            post_visible_upper_nlink,
        );
        drop(replaced);
        zero_links
    }

    pub(super) fn record_upper_nlink(&self, visible_upper_nlink: u64) {
        self.state
            .lock_irqsave()
            .lower_aliases
            .set_last_known_upper_nlink(visible_upper_nlink);
    }

    pub(super) fn last_known_upper_nlink(&self) -> u64 {
        self.state
            .lock_irqsave()
            .lower_aliases
            .last_known_upper_nlink()
    }

    pub(super) fn logical_nlink(&self, native_nlink: u64, has_upper: bool) -> u64 {
        let state = self.state.lock_irqsave();
        if state.retired {
            return 0;
        }
        let has_live_private = state
            .private_backing
            .as_ref()
            .is_some_and(|backing| backing.link_present);
        state
            .lower_aliases
            .logical_nlink(native_nlink, has_upper, has_live_private)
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

    #[cfg(all(test, feature = "host-test"))]
    pub(super) fn live_owner_count(&self) -> usize {
        self.state.lock_irqsave().live_owners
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
            let private_backing = state.private_backing.take().map(|backing| backing.locator);
            let tokens = detach_state_keys(&mut state, Some(&mut table), self);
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
        let private_backing = state.private_backing.take();
        let tokens = if let Some(fs) = self.fs.upgrade() {
            let mut table = fs.identities.0.lock_irqsave();
            detach_state_keys(state, Some(&mut table), this)
        } else {
            detach_state_keys(state, None, this)
        };
        // Drop all backing identity tokens outside the overlay registry lock.
        drop(tokens);
        drop(private_backing);
    }
}

fn detach_state_keys(
    state: &mut IdentityState,
    mut table: Option<&mut BTreeMap<NativeInode, Weak<OverlayIdentity>>>,
    owner: *const OverlayIdentity,
) -> Vec<Option<InodeIdentityToken>> {
    let keys = core::mem::take(&mut state.keys);
    let mut tokens = Vec::with_capacity(keys.len());
    for (key, token) in keys {
        if let Some(table) = table.as_deref_mut()
            && table
                .get(&key)
                .is_some_and(|existing| core::ptr::eq(existing.as_ptr(), owner))
        {
            table.remove(&key);
        }
        tokens.push(token);
    }
    state.lower_aliases.drain_tokens(&mut tokens);
    tokens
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
        let (identity, _) =
            self.resolve_or_create(fs, location, upper, LowerAliasState::default(), |_| false);
        identity
    }

    pub(super) fn get_or_create_for_file(
        &self,
        fs: &Arc<OverlayFs>,
        location: &Location,
        upper: bool,
        lower_slot: Option<&LowerSlotKey>,
    ) -> (Arc<OverlayIdentity>, bool) {
        let initial_lower_nlink = (!upper)
            .then(|| location.metadata().ok().map(|meta| meta.nlink))
            .flatten();
        self.resolve_or_create(
            fs,
            location,
            upper,
            LowerAliasState::new_for_file(!upper, initial_lower_nlink),
            |existing| {
                !upper && lower_slot.is_some_and(|slot| existing.has_copied_lower_slot(slot))
            },
        )
    }

    pub(super) fn create_unindexed(&self, fs: &Arc<OverlayFs>) -> Arc<OverlayIdentity> {
        OverlayIdentity::new(fs, BTreeMap::new(), LowerAliasState::default())
    }

    fn resolve_or_create(
        &self,
        fs: &Arc<OverlayFs>,
        location: &Location,
        upper: bool,
        lower_aliases: LowerAliasState,
        should_reject: impl Fn(&OverlayIdentity) -> bool,
    ) -> (Arc<OverlayIdentity>, bool) {
        let binding = NativeKeyBinding::from_location(location, upper);
        let key = binding.key;
        let mut unused_reservation = binding.reservation;
        let lookup = {
            let mut table = self.0.lock_irqsave();
            if let Some(existing) = table.get(&key).and_then(Weak::upgrade) {
                if should_reject(&existing) {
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
                let identity = OverlayIdentity::new(fs, keys, lower_aliases);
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
}
