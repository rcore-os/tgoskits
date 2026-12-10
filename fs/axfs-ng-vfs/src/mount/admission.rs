//! Operation-local reservations of physical mount relations.

use hashbrown::HashSet;

use super::{
    Arc, HashMap, Location, MountAnchor, MountNamespace, Mountpoint, ReferenceKey,
    TerminalMountAscent, TerminalMountCrossing, TerminalSlotError, TopologyUpdate, Vec,
    terminal::{TerminalBinding, TerminalPathTrace},
};
use crate::{DentryId, DentryPosition, VfsError, VfsResult};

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

/// The direct cover slots of a selected non-mount-root backing directory.
/// Neither the slot keys nor the absence check follow a covering mount.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct TerminalStartCover {
    entry: DentryId,
    directory: DentryId,
    name: Arc<str>,
}

pub(super) enum TerminalStartRelation<'a> {
    NamespaceRoot(&'a Arc<Mountpoint>),
    SelectedMountRoot(&'a Arc<Mountpoint>),
    Uncovered(&'a Arc<Mountpoint>, TerminalStartCover),
    Covered(&'a Location, &'a ObservedStartCover),
}

impl TerminalStartCover {
    pub(super) fn from_position(
        start: &Location,
        position: &DentryPosition,
    ) -> Result<Self, TerminalSlotError> {
        if start.is_root_of_mount() || !start.entry().has_ordered_backing_binding() {
            return Err(TerminalSlotError::Unsupported);
        }
        let DentryPosition::Linked { parent, name } = position else {
            return Err(TerminalSlotError::Reobserve);
        };
        let directory = start
            .entry()
            .as_dir()
            .map_err(TerminalSlotError::Rejected)?;
        // A reservation in start excludes changes to start's own binding
        // only if its enclosing directory uses the same ordered gate.
        if !parent
            .as_dir()
            .is_ok_and(|parent| directory.shares_ordered_gate(parent))
        {
            return Err(TerminalSlotError::Unsupported);
        }
        Ok(Self {
            entry: start.entry().id(),
            directory: parent.id(),
            name: name.clone(),
        })
    }

    pub(super) fn is_covered_locked(&self, mount: &Mountpoint) -> bool {
        let children = mount.children.lock();
        children.contains_key(&ReferenceKey::Entry(self.entry))
            || children.contains_key(&self.legacy_key())
    }

    fn legacy_key(&self) -> ReferenceKey {
        ReferenceKey::LegacySlot(Some(self.directory), self.name.clone())
    }

    fn into_slots(self) -> [CoverSlot; 2] {
        [
            CoverSlot::Entry(ReferenceKey::Entry(self.entry)),
            CoverSlot::Name(self.directory, self.name),
        ]
    }
}

/// An occupied direct slot over an explicitly selected backing directory.
/// Keep the child mount alive, but not the anchor's name reservation.
#[derive(Clone)]
pub(super) struct ObservedStartCover {
    slot: TerminalStartCover,
    child: Arc<Mountpoint>,
}

impl ObservedStartCover {
    pub(super) fn capture_locked(
        start: &Location,
        slot: TerminalStartCover,
        topology: &mut TopologyUpdate<'_>,
    ) -> Result<Self, TerminalSlotError> {
        let child = Self::direct_child_locked(start, &slot, topology)?
            .ok_or(TerminalSlotError::Unsupported)?;
        Ok(Self { slot, child })
    }

    pub(super) fn matches_slot(&self, slot: &TerminalStartCover) -> bool {
        &self.slot == slot
    }

    fn direct_child_locked(
        start: &Location,
        slot: &TerminalStartCover,
        topology: &mut TopologyUpdate<'_>,
    ) -> Result<Option<Arc<Mountpoint>>, TerminalSlotError> {
        let parent = start.mountpoint();
        let key = ReferenceKey::Entry(slot.entry);
        let child = {
            let children = parent.children.lock();
            if children.contains_key(&slot.legacy_key()) {
                return Err(TerminalSlotError::Unsupported);
            }
            children.get(&key).cloned()
        };
        let Some(child) = child else {
            return Ok(None);
        };
        let Some((containing, anchor)) = child.binding() else {
            return Err(TerminalSlotError::Reobserve);
        };
        topology.keep_mount(&containing);
        if !Arc::ptr_eq(parent, &containing)
            || anchor.key() != &key
            || !anchor.covered.ptr_eq(start.entry())
            || anchor.directory_id() != Some(slot.directory)
            || anchor.name() != Some(slot.name.as_ref())
            || child.active_uses.lock().normally_unmounted
        {
            return Err(TerminalSlotError::Reobserve);
        }
        if !child.root.is_dir()
            || child.children.lock().contains_key(&MountAnchor::ROOT_KEY)
            || child.relations.lock().detached_owner
        {
            return Err(TerminalSlotError::Unsupported);
        }
        Ok(Some(child))
    }

    fn check_locked(
        &self,
        start: &Location,
        topology: &mut TopologyUpdate<'_>,
    ) -> Result<(), TerminalSlotError> {
        match Self::direct_child_locked(start, &self.slot, topology) {
            Ok(Some(child)) if Arc::ptr_eq(&child, &self.child) => {}
            Ok(_) | Err(TerminalSlotError::Unsupported) => {
                return Err(TerminalSlotError::Reobserve);
            }
            Err(error) => return Err(error),
        }
        if self.child.relations.lock().unmount_intents != 0 {
            return Err(TerminalSlotError::Rejected(VfsError::ResourceBusy));
        }
        Ok(())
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
    mounts: Vec<Arc<Mountpoint>>,
    covers: Vec<(Arc<Mountpoint>, CoverSlot)>,
}

impl TerminalRelations {
    /// Validates the actual parent/anchor/child edges and reserves those
    /// relations and the cover slots of the observed dentry bindings.
    pub(super) fn acquire_locked(
        namespace: &MountNamespace,
        parent: &Location,
        name: &str,
        expected: Option<&Location>,
        trace: &TerminalPathTrace<'_>,
        start: Option<TerminalStartRelation<'_>>,
        topology: &mut TopologyUpdate<'_>,
    ) -> Result<Self, TerminalSlotError> {
        let root = namespace.root_mount();
        topology.keep_mount(&root);
        if let Some(TerminalStartRelation::NamespaceRoot(expected_root)) = &start
            && !Arc::ptr_eq(&root, expected_root)
        {
            return Err(TerminalSlotError::Reobserve);
        }

        let mount = parent.mountpoint();
        let mut covers = Vec::new();
        let lineage = Self::visible_lineage(&root, mount, topology, |uncovered| {
            covers.push((uncovered.clone(), CoverSlot::Entry(MountAnchor::ROOT_KEY)));
        })?;

        let mut covered_mount = None;
        let mut parent_is_covered_start = false;
        match start {
            Some(TerminalStartRelation::SelectedMountRoot(start_mount)) => {
                if !lineage.iter().any(|mount| Arc::ptr_eq(mount, start_mount))
                    || start_mount
                        .children
                        .lock()
                        .contains_key(&MountAnchor::ROOT_KEY)
                {
                    return Err(TerminalSlotError::Reobserve);
                }
            }
            Some(TerminalStartRelation::Uncovered(start_mount, start_cover)) => {
                if !lineage.iter().any(|mount| Arc::ptr_eq(mount, start_mount))
                    || start_cover.is_covered_locked(start_mount)
                {
                    return Err(TerminalSlotError::Reobserve);
                }
                covers.extend(
                    start_cover
                        .into_slots()
                        .map(|slot| (start_mount.clone(), slot)),
                );
            }
            Some(TerminalStartRelation::Covered(start, proof)) => {
                let start_mount = start.mountpoint();
                if !lineage.iter().any(|mount| Arc::ptr_eq(mount, start_mount)) {
                    return Err(TerminalSlotError::Reobserve);
                }
                proof.check_locked(start, topology)?;
                parent_is_covered_start = parent.ptr_eq(start);
                covers.extend(
                    proof
                        .slot
                        .clone()
                        .into_slots()
                        .map(|slot| (start_mount.clone(), slot)),
                );
                covers.push((proof.child.clone(), CoverSlot::Entry(MountAnchor::ROOT_KEY)));
                covered_mount = Some(proof.child.clone());
            }
            _ => {}
        }

        let terminal_name: Arc<str> = name.into();
        let legacy_terminal =
            ReferenceKey::LegacySlot(Some(parent.entry().id()), terminal_name.clone());
        let parent_key = parent.mount_key();
        let expected_key = expected.map(Location::mount_key);
        {
            let children = mount.children.lock();
            if (!parent_is_covered_start && children.contains_key(&parent_key))
                || children.contains_key(&legacy_terminal)
                || expected_key
                    .as_ref()
                    .is_some_and(|key| children.contains_key(key))
            {
                return Err(TerminalSlotError::Reobserve);
            }
        }
        let mut mounts = lineage;
        mounts.extend(covered_mount);
        for binding in &trace.bindings {
            if let Some(crossing) = binding.crossing {
                Self::check_crossing_locked(
                    crossing,
                    binding.slot,
                    &mut mounts,
                    &mut covers,
                    topology,
                )?;
                continue;
            }
            let (parent, name, child) = binding.slot;
            let mount = parent.mountpoint();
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
        for ascent in &trace.ascents {
            Self::check_ascent_locked(ascent, topology)?;
        }
        covers.push((mount.clone(), CoverSlot::Entry(parent_key)));
        if let Some(key) = expected_key {
            covers.push((mount.clone(), CoverSlot::Entry(key)));
        }
        covers.push((
            mount.clone(),
            CoverSlot::Name(parent.entry().id(), terminal_name),
        ));
        let mut seen_covers = HashSet::new();
        covers.retain(|(mount, slot)| seen_covers.insert((Arc::as_ptr(mount), slot.clone())));
        let mut seen_mounts = HashSet::new();
        mounts.retain(|mount| seen_mounts.insert(Arc::as_ptr(mount)));
        let mut detached_owned = false;
        let mut unmount_reserved = false;
        for mount in &mounts {
            if mount.active_uses.lock().normally_unmounted {
                return Err(TerminalSlotError::Reobserve);
            }
            let relations = mount.relations.lock();
            // Pivot may reparent a tree whose anonymous handle can still
            // tear it down. A visited edge must be reservable as well.
            detached_owned |= relations.detached_owner;
            unmount_reserved |= relations.unmount_intents != 0;
        }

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
        for mount in &mounts {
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
        Ok(Self { mounts, covers })
    }

    /// Checks existing visibility without reserving or following a new cover.
    pub(super) fn visible_lineage(
        root: &Arc<Mountpoint>,
        mount: &Arc<Mountpoint>,
        topology: &mut TopologyUpdate<'_>,
        mut uncovered_root: impl FnMut(&Arc<Mountpoint>),
    ) -> Result<Vec<Arc<Mountpoint>>, TerminalSlotError> {
        let mut lineage = Vec::new();
        let mut current = mount.clone();
        loop {
            if current.active_uses.lock().normally_unmounted {
                return Err(TerminalSlotError::Reobserve);
            }
            let uncovered = {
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
                    false
                } else {
                    true
                }
            };
            if uncovered {
                uncovered_root(&current);
            }
            lineage.push(current.clone());
            if Arc::ptr_eq(&current, root) {
                if current.mount_anchor().is_some() {
                    return Err(TerminalSlotError::Reobserve);
                }
                return Ok(lineage);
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
    }

    fn check_crossing_locked(
        crossing: &TerminalMountCrossing,
        (directory, name, backing): TerminalBinding<'_>,
        mounts: &mut Vec<Arc<Mountpoint>>,
        covers: &mut Vec<(Arc<Mountpoint>, CoverSlot)>,
        topology: &mut TopologyUpdate<'_>,
    ) -> Result<(), TerminalSlotError> {
        let mut containing = directory.mountpoint();
        let mut covered = backing.entry();
        for (index, edge) in crossing.covers.iter().enumerate() {
            let key = if index == 0 {
                backing.mount_key()
            } else {
                MountAnchor::ROOT_KEY
            };
            if !Arc::ptr_eq(containing, &edge.parent) || edge.key != key {
                return Err(TerminalSlotError::Reobserve);
            }
            let Some((actual_parent, anchor)) = edge.child.binding() else {
                return Err(TerminalSlotError::Reobserve);
            };
            topology.keep_mount(&actual_parent);
            if !Arc::ptr_eq(&actual_parent, containing)
                || anchor.key() != &edge.key
                || !anchor.covered.ptr_eq(covered)
                || (index == 0
                    && (anchor.directory_id() != Some(directory.entry().id())
                        || anchor.name() != Some(name.as_str())))
                || !containing
                    .children
                    .lock()
                    .get(&edge.key)
                    .is_some_and(|child| Arc::ptr_eq(child, &edge.child))
            {
                return Err(TerminalSlotError::Reobserve);
            }
            covers.extend(CoverSlot::at_anchor(&anchor).map(|slot| (containing.clone(), slot)));
            // An ascent or IN_ROOT reset may leave this mount out of the
            // terminal lineage. Keep the traversed physical edge anyway.
            mounts.push(edge.child.clone());
            containing = &edge.child;
            covered = &edge.child.root;
        }
        if containing
            .children
            .lock()
            .contains_key(&MountAnchor::ROOT_KEY)
        {
            return Err(TerminalSlotError::Reobserve);
        }
        covers.push((containing.clone(), CoverSlot::Entry(MountAnchor::ROOT_KEY)));
        Ok(())
    }

    fn check_ascent_locked(
        ascent: &TerminalMountAscent,
        topology: &mut TopologyUpdate<'_>,
    ) -> Result<(), TerminalSlotError> {
        for (index, edge) in ascent.edges.iter().enumerate() {
            let Some((parent, anchor)) = edge.child.binding() else {
                return Err(TerminalSlotError::Reobserve);
            };
            topology.keep_mount(&parent);
            if !Arc::ptr_eq(&parent, &edge.parent)
                || !Arc::ptr_eq(&anchor, &edge.anchor)
                || !parent
                    .children
                    .lock()
                    .get(anchor.key())
                    .is_some_and(|child| Arc::ptr_eq(child, &edge.child))
            {
                return Err(TerminalSlotError::Reobserve);
            }
            if index + 1 == ascent.edges.len() {
                if anchor.name().is_none()
                    || !anchor
                        .directory(&parent)
                        .is_some_and(|dir| dir.ptr_eq(&ascent.parent))
                {
                    return Err(TerminalSlotError::Reobserve);
                }
            } else if anchor.key() != &MountAnchor::ROOT_KEY {
                return Err(TerminalSlotError::Reobserve);
            }
        }
        // Path replay paired every reverse edge with its recorded descent.
        // Those edges and their attachment slots are reserved by the caller.
        Ok(())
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
        for mount in &self.mounts {
            mount.relations.lock().terminal_edges -= 1;
        }
    }
}
