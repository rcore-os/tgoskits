//! Tracks visible inode links for name-backed and stacked filesystems.
use alloc::{
    collections::BTreeMap,
    string::String,
    sync::{Arc, Weak},
};
use core::sync::atomic::{AtomicUsize, Ordering};

use ax_sync::{Mutex, RawSpinLock};

use crate::{DirEntry, FilesystemId, Location, VfsResult};

#[derive(Clone, Eq, PartialEq, Ord, PartialOrd)]
/// Identifies a backing inode or one visible name while generated directory
/// entries are reconstructed by lookup. Construct through `inode` or `name`.
pub enum DentryIdentity {
    Inode(FilesystemId, u64),
    Name(u64, Option<u64>, String, u64),
}

impl DentryIdentity {
    pub fn name(layer: &Location) -> Self {
        let lower = layer.entry();
        Self::Name(
            layer.mountpoint().mount_id(),
            lower.parent().map(|p| p.inode()),
            lower.name().into(),
            lower.inode(),
        )
    }

    pub fn inode(layer: &Location) -> Self {
        Self::Inode(layer.mountpoint().filesystem_id(), layer.inode())
    }
}

#[derive(Default)]
struct Removals {
    count: AtomicUsize,
    origins: RawSpinLock<BTreeMap<DentryIdentity, Weak<DentryLinks>>>,
}

/// Tracks visible names when a backing inode's link count does not describe the
/// mounted view. The tracker does not retain filesystem, inode, or dentry owners.
pub struct DentryRemovals {
    state: Arc<Removals>,
    pub(crate) names: Mutex<()>,
}

impl Default for DentryRemovals {
    fn default() -> Self {
        Self {
            state: Arc::new(Removals::default()),
            names: Mutex::new(()),
        }
    }
}

impl DentryRemovals {
    pub(crate) fn has_pending(&self) -> bool {
        self.state.count.load(Ordering::Acquire) != 0
    }

    pub(crate) fn track(&self, entry: &DirEntry) -> Arc<DentryLinks> {
        entry
            .user_data()
            .get_or_insert_with(|| DentryLinks::new(&self.state, None, 1))
    }

    /// Rebinds open references before publishing a replacement backing identity.
    pub fn rebind(&self, old: DentryIdentity, new: DentryIdentity) {
        let marker = self.state.origins.lock().get(&old).and_then(Weak::upgrade);
        if let Some(marker) = marker {
            marker.rekey(new);
        }
    }

    /// Joins a synthesized entry to other live references with this identity.
    /// The backend provides its logical link count on the first lookup.
    pub fn associate(&self, entry: &DirEntry, key: DentryIdentity, nlink: u64) -> VfsResult<()> {
        let nlink = usize::try_from(nlink).map_err(|_| crate::VfsError::ValueOverflow)?;
        let mut origins = self.state.origins.lock();
        let marker = if let Some(marker) = origins.get(&key).and_then(Weak::upgrade) {
            marker
        } else {
            if nlink == 0 {
                return Err(crate::VfsError::NotFound);
            }
            let marker = Arc::new(DentryLinks::new(&self.state, Some(key.clone()), nlink));
            origins.insert(key, Arc::downgrade(&marker));
            marker
        };
        drop(origins);
        entry.user_data().insert_shared(marker);
        Ok(())
    }
}

pub(crate) struct DentryLinks {
    names: AtomicUsize,
    state: Arc<Removals>,
    origin: RawSpinLock<Option<DentryIdentity>>,
}

impl DentryLinks {
    fn new(state: &Arc<Removals>, origin: Option<DentryIdentity>, names: usize) -> Self {
        Self {
            state: state.clone(),
            names: AtomicUsize::new(names),
            origin: RawSpinLock::new(origin),
        }
    }

    /// Preserve the source lifetime when its new name has a different backing identity.
    pub(crate) fn adopt_origin(self: &Arc<Self>, entry: &DirEntry) {
        let Some(other) = entry.user_data().get::<Self>() else {
            return;
        };
        if Arc::ptr_eq(self, &other) {
            return;
        }
        let Some(key) = other.origin.lock().clone() else {
            return;
        };
        self.rekey(key);
    }

    fn rekey(self: &Arc<Self>, key: DentryIdentity) {
        let mut origins = self.state.origins.lock();
        let mut previous = self.origin.lock();
        if let Some(old_key) = previous.replace(key.clone())
            && old_key != key
        {
            origins.remove(&old_key);
        }
        origins.insert(key, Arc::downgrade(self));
    }

    pub(crate) fn linked(&self) {
        if self.names.fetch_add(1, Ordering::Relaxed) == 0 {
            self.state.count.fetch_sub(1, Ordering::Release);
        }
    }

    pub(crate) fn unlinked(&self) {
        if self.names.fetch_sub(1, Ordering::Relaxed) == 1 {
            self.state.count.fetch_add(1, Ordering::Release);
            self.forget_origin();
        }
    }

    fn forget_origin(&self) {
        // A later lookup may already have installed a different incarnation.
        let mut origins = self.state.origins.lock();
        if let Some(key) = self.origin.lock().take()
            && origins
                .get(&key)
                .is_some_and(|marker| core::ptr::eq(marker.as_ptr(), self))
        {
            origins.remove(&key);
        }
    }
}

impl Drop for DentryLinks {
    fn drop(&mut self) {
        if *self.names.get_mut() == 0 {
            self.state.count.fetch_sub(1, Ordering::Release);
        }
        self.forget_origin();
    }
}
