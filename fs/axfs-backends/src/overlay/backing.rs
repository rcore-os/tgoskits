//! Object state and short logical reservations for ordered overlay root names.

use alloc::{
    collections::{BTreeMap, BTreeSet},
    string::{String, ToString},
    sync::{Arc, Weak},
};
use core::sync::atomic::{AtomicU64, Ordering};

use ax_sync::Mutex;
use axfs_ng_vfs::{DentryPosition, Location, NodeType, RenameOptions, VfsError, VfsResult};

use super::{CopyHandoff, OverlayFs, copy_detached, copy_entry_inner, is_opaque};

#[derive(Default)]
pub(super) struct RootBindings {
    active: BTreeMap<String, Weak<BackingState>>,
    pub(super) claimed: BTreeSet<String>,
}

pub(super) struct RootClaims<'a> {
    fs: &'a OverlayFs,
    names: [Option<&'a str>; 2],
}

impl Drop for RootClaims<'_> {
    fn drop(&mut self) {
        for name in self.names.into_iter().flatten() {
            let retired = self.fs.root_bindings.lock().claimed.take(name);
            drop(retired);
        }
    }
}

impl OverlayFs {
    /// Claim logical names without waiting for another namespace operation.
    /// The returned guard holds no lock and performs no backend work on drop.
    pub(super) fn claim_root<'a>(
        &'a self,
        names: [Option<&'a str>; 2],
    ) -> VfsResult<Option<RootClaims<'a>>> {
        if !self.share_root || names.iter().all(Option::is_none) {
            return Ok(None);
        }
        let mut bindings = self.root_bindings.lock();
        if names
            .into_iter()
            .flatten()
            .any(|n| bindings.claimed.contains(n))
        {
            return Err(VfsError::ResourceBusy);
        }
        for name in names.into_iter().flatten() {
            bindings.claimed.insert(name.to_string());
        }
        Ok(Some(RootClaims { fs: self, names }))
    }

    pub(super) fn active_backing(&self, name: &str) -> Option<Arc<BackingState>> {
        self.root_bindings.lock().active.get(name)?.upgrade()
    }

    /// Called under the name's logical reservation. The name locates a live
    /// binding, not an object: reuse requires the actual lower dentry too.
    pub(super) fn share_lower(self: &Arc<Self>, name: &str, lower: &Location) -> Arc<BackingState> {
        if let Some(active) = self.active_backing(name)
            && active.matches_lower(lower)
        {
            return active;
        }
        let backing = Arc::new(BackingState {
            fs: Arc::downgrade(self),
            name: name.to_string(),
            lower: lower.clone(),
            phase: Mutex::new(Phase::Lower),
        });
        let retired = self
            .root_bindings
            .lock()
            .active
            .insert(name.to_string(), Arc::downgrade(&backing));
        drop(retired);
        backing
    }

    /// Disassociate a slot without changing the object retained by old files.
    pub(super) fn retire_root(&self, name: &str) {
        let retired = self.root_bindings.lock().active.remove(name);
        drop(retired);
    }
}

pub(super) fn ordered_dir(location: &Location) -> bool {
    location
        .entry()
        .as_dir()
        .is_ok_and(|dir| dir.inner().ordered_namespace().is_some())
}

pub(super) fn ordered_regular_binding(parent: &Location, name: &str, child: &Location) -> bool {
    child.node_type() == NodeType::RegularFile
        && Arc::ptr_eq(parent.mountpoint(), child.mountpoint())
        && core::ptr::addr_eq(parent.entry().filesystem(), child.entry().filesystem())
        && parent.entry().as_dir().is_ok_and(|dir| {
            dir.inner().ordered_namespace().is_some() && dir.inner().is_cacheable_child(name)
        })
        && matches!(
            child.entry().position(),
            DentryPosition::Linked { parent: owner, name: component }
                if owner.ptr_eq(parent.entry()) && component.as_ref() == name
        )
}

pub(super) struct BackingState {
    fs: Weak<OverlayFs>,
    // The original binding name is used only while this object is lower.
    name: String,
    lower: Location,
    phase: Mutex<Phase>,
}

enum Phase {
    Lower,
    Copying(u64),
    Upper(Location),
}

impl BackingState {
    pub(super) fn inode(&self) -> u64 {
        self.lower.inode()
    }

    pub(super) fn matches_lower(&self, lower: &Location) -> bool {
        self.lower.ptr_eq(lower) && !matches!(&*self.phase.lock(), Phase::Upper(_))
    }

    pub(super) fn upper(&self) -> Option<Location> {
        match &*self.phase.lock() {
            Phase::Upper(upper) => Some(upper.clone()),
            _ => None,
        }
    }

    pub(super) fn current(&self) -> Location {
        self.upper().unwrap_or_else(|| self.lower.clone())
    }

    pub(super) fn promote(
        &self,
        fs: &OverlayFs,
        publish: super::PublishCopy<'_>,
    ) -> VfsResult<Location> {
        if let Some(upper) = self.upper() {
            return Ok(upper);
        }
        if !self.is_active(fs) {
            return self.promote_detached(fs);
        }
        let _order = fs.private.as_ref().map(|layers| layers.order.lock());
        let _claim = fs.claim_root([Some(&self.name), None])?;
        self.promote_claimed(fs, publish)
    }

    // The caller already holds the original root name, including on rename.
    pub(super) fn promote_claimed(
        &self,
        fs: &OverlayFs,
        publish: super::PublishCopy<'_>,
    ) -> VfsResult<Location> {
        if let Some(upper) = self.upper() {
            return Ok(upper);
        }
        if !self.is_active(fs) {
            return self.promote_detached(fs);
        }
        let upper = fs.upper_dir.as_ref().ok_or(VfsError::ReadOnlyFilesystem)?;
        let lower = fs.lower_dirs.first().ok_or(VfsError::BadState)?;
        if is_opaque(upper)? || !lower.lookup_no_follow(&self.name)?.ptr_eq(&self.lower) {
            return Err(VfsError::NotFound);
        }

        self.copy_once(|ticket| {
            copy_entry_inner(
                fs,
                &self.lower,
                upper,
                &self.name,
                CopyHandoff::Shared(ticket),
                publish,
            )
        })
    }

    fn is_active(&self, fs: &OverlayFs) -> bool {
        fs.active_backing(&self.name)
            .as_deref()
            .is_some_and(|active| core::ptr::eq(active, self))
    }

    fn promote_detached(&self, fs: &OverlayFs) -> VfsResult<Location> {
        self.copy_once(|ticket| {
            let private = copy_detached(fs, &self.lower)?;
            ticket.install(private.clone());
            Ok(private)
        })
    }

    fn copy_once(
        &self,
        copy: impl FnOnce(&CopyTicket<'_>) -> VfsResult<Location>,
    ) -> VfsResult<Location> {
        static NEXT_COPY: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_COPY.fetch_add(1, Ordering::Relaxed);
        {
            let mut phase = self.phase.lock();
            match &*phase {
                Phase::Lower => *phase = Phase::Copying(id),
                Phase::Copying(_) => return Err(VfsError::ResourceBusy),
                Phase::Upper(upper) => return Ok(upper.clone()),
            }
        }
        let ticket = CopyTicket { owner: self, id };
        copy(&ticket)
    }
}

impl Drop for BackingState {
    fn drop(&mut self) {
        if let Some(fs) = self.fs.upgrade() {
            let mut bindings = fs.root_bindings.lock();
            if bindings
                .active
                .get(&self.name)
                .is_some_and(|active| core::ptr::eq(active.as_ptr(), self))
            {
                let retired = bindings.active.remove(&self.name);
                drop(bindings);
                drop(retired);
            }
        }
    }
}

pub(super) struct CopyTicket<'a> {
    owner: &'a BackingState,
    id: u64,
}

impl CopyTicket<'_> {
    pub(super) fn install(&self, upper: Location) {
        let mut phase = self.owner.phase.lock();
        if matches!(&*phase, Phase::Copying(id) if *id == self.id) {
            *phase = Phase::Upper(upper);
        }
    }
}

impl Drop for CopyTicket<'_> {
    fn drop(&mut self) {
        let mut phase = self.owner.phase.lock();
        if matches!(&*phase, Phase::Copying(id) if *id == self.id) {
            *phase = Phase::Lower;
        }
    }
}
