//! Operation-local reservations of physical mount relations.

use hashbrown::HashSet;

use super::{
    Arc, HashMap, Location, MountAnchor, MountNamespace, Mountpoint, ReferenceKey,
    TerminalAncestor, TerminalSlotError, TopologyUpdate, Vec,
};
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

/// Registration and writer checks run under topology. Release only takes
/// this mount's short lock, and never drops a mount or dentry under it.
#[derive(Debug, Default)]
pub(super) struct MountRelations {
    pub(super) detached_owner: bool,
    pub(super) terminal_edges: usize,
    pub(super) unmount_intents: usize,
    terminal_covers: HashMap<CoverSlot, usize>,
    attach_intents: HashSet<CoverSlot>,
}

impl Mountpoint {
    pub(super) fn check_terminal_edge_locked(&self) -> VfsResult<()> {
        if self.relations.lock().terminal_edges != 0 {
            return Err(VfsError::ResourceBusy);
        }
        Ok(())
    }

    pub(super) fn check_cover_locked(&self, anchor: &MountAnchor) -> VfsResult<()> {
        let slots = CoverSlot::at_anchor(anchor);
        let state = self.relations.lock();
        if slots.into_iter().any(|slot| {
            state.terminal_covers.contains_key(&slot) || state.attach_intents.contains(&slot)
        }) {
            return Err(VfsError::ResourceBusy);
        }
        Ok(())
    }
}

/// Keeps a fresh mount's destination slots unavailable to competing writers
/// and terminal admission while preparing the backend owner outside topology.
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

pub(super) struct TerminalRelations {
    lineage: Vec<Arc<Mountpoint>>,
    covers: Vec<(Arc<Mountpoint>, CoverSlot)>,
}

impl TerminalRelations {
    /// Validates the actual parent/anchor/child edges and reserves those
    /// relations and the cover slots of separately reserved dentry bindings.
    pub(super) fn acquire_locked(
        namespace: &MountNamespace,
        parent: &Location,
        name: &str,
        expected: Option<&Location>,
        ancestors: &[TerminalAncestor<'_>],
        topology: &mut TopologyUpdate<'_>,
    ) -> Result<Self, TerminalSlotError> {
        let root = namespace.root_mount();
        topology.keep_mount(&root);

        let mount = parent.mountpoint();
        let mut lineage = Vec::new();
        let mut covers = Vec::new();
        let mut current = mount.clone();
        let mut detached_owned = false;
        let mut unmount_reserved = false;
        loop {
            {
                let relations = current.relations.lock();
                // Pivot may reparent a tree whose anonymous handle can
                // still tear it down. An attached edge alone is not enough.
                detached_owned |= relations.detached_owner;
                unmount_reserved |= relations.unmount_intents != 0;
            }
            if current.active_uses.lock().normally_unmounted {
                return Err(TerminalSlotError::Reobserve);
            }
            {
                let children = current.children.lock();
                if let Some(covering) = children.get(&MountAnchor::ROOT_KEY) {
                    // A root stack is traversable only through its covering
                    // child, not through a sibling hidden below that child.
                    if !lineage
                        .last()
                        .is_some_and(|child| Arc::ptr_eq(child, covering))
                    {
                        return Err(TerminalSlotError::Reobserve);
                    }
                } else {
                    covers.push((current.clone(), CoverSlot::Entry(MountAnchor::ROOT_KEY)));
                }
            }
            lineage.push(current.clone());
            if Arc::ptr_eq(&current, &root) {
                if current.mount_anchor().is_some() {
                    return Err(TerminalSlotError::Reobserve);
                }
                break;
            }
            let Some((containing, anchor)) = current.binding() else {
                return Err(TerminalSlotError::Reobserve);
            };
            topology.keep_mount(&containing);
            if !containing
                .children
                .lock()
                .get(anchor.key())
                .is_some_and(|child| Arc::ptr_eq(child, &current))
            {
                return Err(TerminalSlotError::Reobserve);
            }
            current = containing;
        }

        let terminal_name: Arc<str> = name.into();
        let legacy_terminal =
            ReferenceKey::LegacySlot(Some(parent.entry().id()), terminal_name.clone());
        let parent_key = parent.mount_key();
        let expected_key = expected.map(Location::mount_key);
        {
            let children = mount.children.lock();
            if children.contains_key(&parent_key)
                || children.contains_key(&legacy_terminal)
                || expected_key
                    .as_ref()
                    .is_some_and(|key| children.contains_key(key))
            {
                return Err(TerminalSlotError::Reobserve);
            }
        }
        for edge in ancestors {
            let (parent, name, child) = edge.slot();
            let key = child.mount_key();
            let name: Arc<str> = name.as_str().into();
            let legacy = ReferenceKey::LegacySlot(Some(parent.entry().id()), name.clone());
            {
                let children = mount.children.lock();
                if children.contains_key(&key) || children.contains_key(&legacy) {
                    return Err(TerminalSlotError::Reobserve);
                }
            }
            covers.push((mount.clone(), CoverSlot::Entry(key)));
            covers.push((mount.clone(), CoverSlot::Name(parent.entry().id(), name)));
        }
        covers.push((mount.clone(), CoverSlot::Entry(parent_key)));
        if let Some(key) = expected_key {
            covers.push((mount.clone(), CoverSlot::Entry(key)));
        }
        covers.push((
            mount.clone(),
            CoverSlot::Name(parent.entry().id(), terminal_name),
        ));

        // A pending writer conflicts with the validated relation; a change in
        // the relation itself has already returned Reobserve above.
        if unmount_reserved
            || covers
                .iter()
                .any(|(mount, slot)| mount.relations.lock().attach_intents.contains(slot))
        {
            return Err(TerminalSlotError::Rejected(VfsError::ResourceBusy));
        }
        // An anonymous owner is a capability limit only on the actual,
        // still visible lineage. A stale edge or cover is a reobservation.
        if detached_owned {
            return Err(TerminalSlotError::Unsupported);
        }
        for mount in &lineage {
            mount.relations.lock().terminal_edges += 1;
        }
        for (mount, slot) in &covers {
            *mount
                .relations
                .lock()
                .terminal_covers
                .entry(slot.clone())
                .or_default() += 1;
        }
        Ok(Self { lineage, covers })
    }
}

impl Drop for TerminalRelations {
    fn drop(&mut self) {
        for (mount, slot) in &self.covers {
            let mut state = mount.relations.lock();
            let count = state
                .terminal_covers
                .get_mut(slot)
                .expect("registered terminal cover");
            *count -= 1;
            if *count == 0 {
                state.terminal_covers.remove(slot);
            }
        }
        for mount in &self.lineage {
            mount.relations.lock().terminal_edges -= 1;
        }
    }
}
