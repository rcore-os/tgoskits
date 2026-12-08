//! The namespace slot at which a mount is registered.

use super::{Arc, DirEntry, Location, Mountpoint, ReferenceKey, String, Weak};

/// A frozen terminal component in the containing mount. The covered entry is
/// retained for identity comparisons, not as the source of the registered key
/// or the path across the attachment. The tree owns children, not parents.
#[derive(Debug)]
pub(super) struct MountAnchor {
    pub(super) parent: Weak<Mountpoint>,
    pub(super) covered: DirEntry,
    key: ReferenceKey,
    directory: Option<DirEntry>,
    at_root: bool,
}

impl MountAnchor {
    // Even a bind mount rooted in a non-root dentry has its own root slot.
    pub(super) const ROOT_KEY: ReferenceKey = (0, String::new());

    pub(super) fn capture(target: &Location) -> Arc<Self> {
        let at_root = target.is_root_of_mount();
        Arc::new(Self {
            parent: Arc::downgrade(target.mountpoint()),
            covered: target.entry().clone(),
            key: target.mount_key(),
            directory: target.entry().parent(),
            at_root,
        })
    }

    /// Copy the already registered slot, except when a recursive bind makes
    /// the covered entry itself the root of the copy.
    pub(super) fn in_copy(&self, parent: &Arc<Mountpoint>) -> Arc<Self> {
        let at_root = self.covered.ptr_eq(&parent.root);
        Arc::new(Self {
            parent: Arc::downgrade(parent),
            covered: self.covered.clone(),
            key: if at_root {
                Self::ROOT_KEY
            } else {
                self.key.clone()
            },
            directory: self.directory.clone(),
            at_root,
        })
    }

    pub(super) fn key(&self) -> &ReferenceKey {
        &self.key
    }

    /// `None` denotes a mount stack at the containing mount's root, not an
    /// ordinary named slot. That distinction also applies to file binds.
    pub(super) fn name(&self) -> Option<&str> {
        (!self.at_root).then_some(self.key.1.as_str())
    }

    pub(super) fn directory(&self, parent: &Arc<Mountpoint>) -> Option<Location> {
        self.directory
            .as_ref()
            .map(|entry| Location::new(parent.clone(), entry.clone()))
    }

    pub(super) fn location(&self, parent: Arc<Mountpoint>) -> Location {
        Location::new(parent, self.covered.clone())
    }
}
