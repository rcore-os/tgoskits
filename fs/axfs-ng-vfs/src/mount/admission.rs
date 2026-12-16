//! Exclude competing attachments while backend preparation runs outside topology.
use super::{Arc, MountAnchor, Mountpoint, ReferenceKey, Vec};
use crate::{VfsError, VfsResult};

impl Mountpoint {
    pub(super) fn check_cover_locked(&self, anchor: &MountAnchor) -> VfsResult<()> {
        if self.attach_intents.lock().contains(anchor.key()) {
            return Err(VfsError::ResourceBusy);
        }
        Ok(())
    }
}

/// Each anchor pins its dentry for the entire preparation. The same key
/// therefore identifies both the pending attachment and the published child.
pub(super) struct CoverIntent(Vec<(Arc<Mountpoint>, ReferenceKey)>);

impl CoverIntent {
    pub(super) fn register_locked<'a>(
        sites: impl IntoIterator<Item = (&'a Arc<Mountpoint>, &'a MountAnchor)>,
    ) -> VfsResult<Self> {
        let mut intent = Self(Vec::new());
        for (mount, anchor) in sites {
            let key = anchor.key();
            if !mount.attach_intents.lock().insert(key.clone()) {
                return Err(VfsError::ResourceBusy);
            }
            intent.0.push((mount.clone(), key.clone()));
        }
        Ok(intent)
    }
}

impl Drop for CoverIntent {
    fn drop(&mut self) {
        for (mount, key) in &self.0 {
            mount.attach_intents.lock().remove(key);
        }
    }
}
