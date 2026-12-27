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

    /// Updates persistent overlay lifecycle state after one merged namespace
    /// binding (via unlink or rename overwrite) has definitively disappeared.
    ///
    /// Metadata and private-backing verification I/O errors are treated as
    /// indeterminate and never trigger premature retirement.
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

        let Some((visible_upper_nlink, has_live_private)) =
            self.refresh_visible_upper_nlink(txn.access(), fs, removed_binding)
        else {
            fs.sync_retained_identity(&self.identity);
            return;
        };

        let Some(zero_links) = self.resolve_zero_links(visible_upper_nlink) else {
            fs.sync_retained_identity(&self.identity);
            return;
        };

        if zero_links {
            let private_backing = self.identity.mark_retired_and_detach(fs);
            let cleanup_locator = has_live_private.then_some(private_backing).flatten();
            fs.transition_retired_binding(&self.identity, cleanup_locator.clone());
            if let Some(locator) = cleanup_locator {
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

    fn refresh_visible_upper_nlink(
        &self,
        access: NamespaceAccess<'_>,
        fs: &OverlayFs,
        removed_binding: &OverlayBacking,
    ) -> Option<(u64, bool)> {
        let has_private = match self.identity.verify_private_backing_in(fs, access) {
            Ok(present) => present,
            Err(_) => return None,
        };
        let upper_loc = removed_binding.upper().cloned().or_else(|| self.upper());
        match upper_loc {
            Some(upper) => match upper.metadata() {
                Ok(meta) => {
                    let visible = LowerAliasState::visible_upper_nlink(meta.nlink, has_private);
                    self.identity.record_upper_nlink(visible);
                    Some((visible, has_private))
                }
                // Backends without orphan storage (such as FAT) report NotFound
                // once their sole directory record has been removed.
                Err(VfsError::NotFound)
                    if removed_binding.upper().is_some()
                        || self.identity.last_known_upper_nlink() == 0 =>
                {
                    self.identity.record_upper_nlink(0);
                    Some((0, has_private))
                }
                Err(_) => None,
            },
            None => Some((self.identity.last_known_upper_nlink(), has_private)),
        }
    }

    fn resolve_zero_links(&self, visible_upper_nlink: u64) -> Option<bool> {
        if let Some(zero) = self.identity.is_zero_links(visible_upper_nlink) {
            return Some(zero);
        }
        if self.origin_is_upper {
            return None;
        }
        let meta = self.origin.as_ref()?.metadata().ok()?;
        Some(
            self.identity
                .cache_initial_lower_nlink_and_check_zero(meta.nlink, visible_upper_nlink),
        )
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
