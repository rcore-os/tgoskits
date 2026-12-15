//! Reserve attachment destinations while preparing a mount outside the topology lock.
use hashbrown::HashSet;

use super::{Arc, MountAnchor, Mountpoint, ReferenceKey, Vec};
use crate::{DentryId, VfsError, VfsResult};

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) enum CoverSlot {
    Entry(ReferenceKey),
    Name(DentryId, Arc<str>),
}

impl CoverSlot {
    fn at_anchor(anchor: &MountAnchor) -> impl Iterator<Item = Self> {
        let name = anchor
            .directory_id()
            .zip(anchor.name())
            .map(|(parent, name)| Self::Name(parent, name.into()));
        core::iter::once(Self::Entry(anchor.key().clone())).chain(name)
    }
}

#[derive(Debug, Default)]
pub(super) struct MountRelations {
    attach_intents: HashSet<CoverSlot>,
}

impl Mountpoint {
    pub(super) fn check_cover_locked(&self, anchor: &MountAnchor) -> VfsResult<()> {
        let slots = CoverSlot::at_anchor(anchor);
        let state = self.relations.lock();
        if slots
            .into_iter()
            .any(|slot| state.attach_intents.contains(&slot))
        {
            return Err(VfsError::ResourceBusy);
        }
        Ok(())
    }
}

/// Keeps a fresh mount's destination slots unavailable to competing writers
/// while preparing the backend owner outside topology.
pub(super) struct CoverIntent(Vec<(Arc<Mountpoint>, CoverSlot)>);

impl CoverIntent {
    pub(super) fn register_locked<'a>(
        sites: impl IntoIterator<Item = (&'a Arc<Mountpoint>, &'a MountAnchor)>,
    ) -> VfsResult<Self> {
        let sites: Vec<_> = sites.into_iter().collect();
        for (mount, anchor) in &sites {
            mount.check_cover_locked(anchor)?;
        }
        let mut intent = Self(Vec::new());
        for (mount, anchor) in sites {
            for slot in CoverSlot::at_anchor(anchor) {
                mount.relations.lock().attach_intents.insert(slot.clone());
                intent.0.push((mount.clone(), slot));
            }
        }
        Ok(intent)
    }
}

impl Drop for CoverIntent {
    fn drop(&mut self) {
        for (mount, slot) in &self.0 {
            mount.relations.lock().attach_intents.remove(slot);
        }
    }
}
