//! Live merged inode owners shared across all aliases of one overlay identity.
//!
//! Ordered top-down: lookup/selection (`select`, `select_dir`), private backing
//! recovery, double-checked publication (`publish_owner`), lifecycle updates
//! (`copied`, `record_binding_removed`, `mark_dir_removed`), and terminal `Drop`.

use alloc::{
    collections::BTreeMap,
    sync::{Arc, Weak},
};

use ax_sync::{Mutex, RawSpinLock};
use axfs_ng_vfs::{
    InodeIdentityToken, InodeLock, Location, NamespaceAccess, NamespaceWrite, TypeMap, VfsError,
    VfsResult,
};

use super::{
    OverlayFs,
    alias::{LowerAliasState, LowerSlotBinding},
    backing::OverlayBacking,
    identity::{OverlayIdentity, PrivateBackingLocator},
};

/// Unique live `InodeOwner` registry keyed by merged overlay inode ID.
///
/// `IdentityRegistry` maps native lower/upper keys to a single `OverlayIdentity`,
/// while `InodeOwners` ensures all aliases belonging to the same live identity
/// share one `InodeOwner`, one `metadata_lock`, and one terminal retirement point.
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
    pub(super) fn select(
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

        if registered && let Some(owner) = self.find_existing(&identity) {
            if upper {
                owner.attach_upper(location);
            }
            if identity.has_private_backing_locator() {
                identity.verify_private_backing_in(fs, access)?;
            }
            return Ok(owner);
        }

        // Recover an already promoted upper backing from the overlay-owned
        // private work_dir locator outside all registry locks.
        let recovered_upper = if !upper && registered {
            identity.recover_private_backing(fs, access)?
        } else {
            if upper && registered && identity.has_private_backing_locator() {
                identity.verify_private_backing_in(fs, access)?;
            }
            None
        };

        let initial_upper = if upper {
            Some(location.clone())
        } else {
            recovered_upper
        };
        Ok(self.publish_owner(
            fs,
            Some(access),
            identity,
            registered,
            Some(location.clone()),
            upper,
            initial_upper,
        ))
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

        if registered && let Some(owner) = self.find_existing(&identity) {
            if let Some(upper) = upper {
                owner.attach_upper(upper);
            }
            return owner;
        }

        self.publish_owner(
            fs,
            None,
            identity,
            registered,
            origin,
            origin_is_upper,
            upper.cloned(),
        )
    }

    fn find_existing(&self, identity: &OverlayIdentity) -> Option<Arc<InodeOwner>> {
        self.0.lock().get(&identity.inode()).and_then(Weak::upgrade)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn publish_owner(
        &self,
        fs: &Arc<OverlayFs>,
        access: Option<NamespaceAccess<'_>>,
        identity: Arc<OverlayIdentity>,
        registered: bool,
        origin: Option<Location>,
        origin_is_upper: bool,
        initial_upper: Option<Location>,
    ) -> Arc<InodeOwner> {
        // Pre-register outside `self.0` so `InodeOwners` never nests with
        // `OverlayIdentity::state`. If a racing lookup already published an
        // owner, undo this reservation after dropping `self.0`.
        identity.register_live_owner();

        if !registered {
            return Arc::new(InodeOwner {
                fs: Arc::downgrade(fs),
                identity,
                user_data: RawSpinLock::default(),
                metadata_lock: InodeLock::new(),
                origin,
                origin_is_upper,
                registered,
                state: Mutex::new_initialized(InodeState {
                    upper: initial_upper,
                }),
            });
        }

        let existing = {
            let mut owners = self.0.lock();
            if let Some(owner) = owners.get(&identity.inode()).and_then(Weak::upgrade) {
                Some(owner)
            } else {
                let owner = Arc::new(InodeOwner {
                    fs: Arc::downgrade(fs),
                    identity,
                    user_data: RawSpinLock::default(),
                    metadata_lock: InodeLock::new(),
                    origin,
                    origin_is_upper,
                    registered,
                    state: Mutex::new_initialized(InodeState {
                        upper: initial_upper,
                    }),
                });
                owners.insert(owner.identity.inode(), Arc::downgrade(&owner));
                return owner;
            }
        };

        let owner = existing.expect("winning branch returned above");
        let should_notify = identity.unregister_live_owner_and_claim_retirement();
        debug_assert!(!should_notify);
        if should_notify {
            fs.notify_inode_retired(identity.inode());
        }
        if let Some(upper) = initial_upper {
            owner.attach_upper(&upper);
            if let Some(access) = access {
                access.defer_drop(upper);
            }
        }
        if let Some(origin) = origin
            && let Some(access) = access
        {
            access.defer_drop(origin);
        }
        owner
    }
}

impl InodeOwner {
    pub(super) fn inode(&self) -> u64 {
        self.identity.inode()
    }

    pub(super) fn current(&self) -> Location {
        self.upper()
            .unwrap_or_else(|| self.origin.clone().expect("file owner has origin"))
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

    pub(super) fn logical_nlink(&self, native_nlink: u64, has_upper: bool) -> u64 {
        self.identity.logical_nlink(native_nlink, has_upper)
    }

    pub(super) fn verify_private_backing_in(
        &self,
        fs: &OverlayFs,
        access: NamespaceAccess<'_>,
    ) -> VfsResult<bool> {
        self.identity.verify_private_backing_in(fs, access)
    }

    pub(super) fn needs_private_backing_on_copy_up(&self, lower: &Location) -> VfsResult<bool> {
        self.identity.needs_private_backing_on_copy_up(lower)
    }

    pub(super) fn record_upper_link_created(
        &self,
        access: NamespaceAccess<'_>,
        fs: &OverlayFs,
        installed_upper: &Location,
    ) {
        let Ok(has_private) = self.identity.verify_private_backing_in(fs, access) else {
            return;
        };
        if let Ok(meta) = installed_upper.metadata() {
            self.identity
                .record_upper_nlink(LowerAliasState::visible_upper_nlink(
                    meta.nlink,
                    has_private,
                ));
        }
    }

    pub(super) fn mark_dir_removed(&self, fs: &OverlayFs) {
        let private_backing = self.identity.mark_retired_and_detach(fs);
        fs.transition_retired_binding(&self.identity, private_backing);
    }

    /// Prepares file-removal accounting inside the active `NamespaceWrite`
    /// transaction (outside table locks) before a destructive unlink or rename
    /// overwrite executes.
    ///
    /// Fails closed before any physical mutation if private-backing
    /// verification or required metadata cannot be read reliably.
    pub(super) fn prepare_binding_removal(
        self: &Arc<Self>,
        access: NamespaceAccess<'_>,
        fs: &Arc<OverlayFs>,
        binding: &OverlayBacking,
    ) -> VfsResult<PreparedBindingRemoval> {
        let has_live_private = self.identity.verify_private_backing_in(fs, access)?;
        let (removed_upper, lower_slot, upper_loc) = match binding {
            OverlayBacking::Upper { selected } => (true, None, Some(selected.clone())),
            OverlayBacking::Lower { selected } => (
                false,
                LowerSlotBinding::from_location(selected),
                self.upper(),
            ),
            OverlayBacking::Directory { .. } => return Err(VfsError::IsADirectory),
        };
        let pre_visible_upper_nlink = match upper_loc {
            Some(upper) => match upper.metadata() {
                Ok(meta) => LowerAliasState::visible_upper_nlink(meta.nlink, has_live_private),
                // Backends without orphan storage (such as FAT) report NotFound
                // if the upper entry was already unlinked by an earlier removal.
                Err(VfsError::NotFound)
                    if !removed_upper && self.identity.last_known_upper_nlink() == 0 =>
                {
                    0
                }
                Err(error) => return Err(error),
            },
            None => self.identity.last_known_upper_nlink(),
        };
        let initial_lower_nlink = if self.identity.needs_initial_lower_nlink() {
            let lower_src = match binding {
                OverlayBacking::Lower { selected } => Some(selected),
                _ => (!self.origin_is_upper)
                    .then_some(self.origin.as_ref())
                    .flatten(),
            };
            Some(lower_src.ok_or(VfsError::BadState)?.metadata()?.nlink)
        } else {
            None
        };
        Ok(PreparedBindingRemoval {
            owner: self.clone(),
            fs: fs.clone(),
            removed_upper,
            lower_slot,
            initial_lower_nlink,
            pre_visible_upper_nlink,
            has_live_private,
        })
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
            && let Err(unused) = self.identity.install_private_backing(fs, locator)
        {
            let cleanup_id = fs.register_cleanup_pending(unused.clone());
            fs.remove_private_backing_in(txn, cleanup_id, &unused);
        }
        let visible_upper_nlink = self
            .identity
            .verify_private_backing_in(fs, txn.access())
            .ok()
            .and_then(|has_private| {
                upper
                    .metadata()
                    .ok()
                    .map(|meta| LowerAliasState::visible_upper_nlink(meta.nlink, has_private))
            });
        self.attach_upper(upper);
        self.identity.bind_location(fs, upper, true);
        self.identity
            .record_copy_up(lower_slot, visible_upper_nlink);
        fs.sync_retained_identity(&self.identity);
    }
}

/// Pre-verified file-removal accounting snapshot captured inside
/// `NamespaceWrite` before a destructive unlink or rename overwrite.
///
/// Once the physical mutation definitively removes the binding, [`Self::commit`]
/// performs logical link accounting and retirement purely in memory without
/// relying on post-commit metadata or `work_dir` verification I/O.
pub(super) struct PreparedBindingRemoval {
    owner: Arc<InodeOwner>,
    fs: Arc<OverlayFs>,
    removed_upper: bool,
    lower_slot: Option<LowerSlotBinding>,
    initial_lower_nlink: Option<u64>,
    pre_visible_upper_nlink: u64,
    has_live_private: bool,
}

impl PreparedBindingRemoval {
    pub(super) fn commit(self, txn: &mut NamespaceWrite<'_>) {
        let post_visible_upper_nlink = if self.removed_upper {
            self.pre_visible_upper_nlink.saturating_sub(1)
        } else {
            self.pre_visible_upper_nlink
        };
        let zero_links = self.owner.identity.apply_prepared_removal(
            self.lower_slot,
            self.initial_lower_nlink,
            post_visible_upper_nlink,
        );
        if zero_links {
            let private_backing = self.owner.identity.mark_retired_and_detach(&self.fs);
            let cleanup_locator = self.has_live_private.then_some(private_backing).flatten();
            self.fs
                .transition_retired_binding(&self.owner.identity, cleanup_locator.clone());
            if let Some(locator) = cleanup_locator {
                self.fs
                    .remove_private_backing_in(txn, self.owner.identity.inode(), &locator);
            }
        } else {
            self.fs.sync_retained_identity(&self.owner.identity);
        }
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
