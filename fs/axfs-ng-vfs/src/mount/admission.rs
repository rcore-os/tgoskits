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

/// The direct cover slot of an explicitly selected backing directory.
/// Neither the keys nor the absence check resolve a covering mount.
#[derive(Clone, PartialEq, Eq)]
pub(super) enum TerminalStartCover {
    Root,
    Named {
        entry: DentryId,
        directory: DentryId,
        name: Arc<str>,
    },
    /// Certified by an actual native expected-entry observation, not ordered
    /// backing. Keep the real namespace key as well as the selected identity.
    Native {
        entry: DentryId,
        directory: DentryId,
        name: Arc<str>,
        key: ReferenceKey,
    },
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
        let directory = start
            .entry()
            .as_dir()
            .map_err(TerminalSlotError::Rejected)?;
        if start.is_root_of_mount() {
            // The mount identifies its root; it has no enclosing name slot.
            // Ordered name support is checked when reserving the walked slots.
            return Ok(Self::Root);
        }
        if !start.entry().has_ordered_backing_binding() {
            return Err(TerminalSlotError::Unsupported);
        }
        let DentryPosition::Linked { parent, name } = position else {
            return Err(TerminalSlotError::Reobserve);
        };
        // The enclosing binding must use the selected directory's gate.
        if !parent
            .as_dir()
            .is_ok_and(|parent| directory.shares_ordered_gate(parent))
        {
            return Err(TerminalSlotError::Unsupported);
        }
        Ok(Self::Named {
            entry: start.entry().id(),
            directory: parent.id(),
            name: name.clone(),
        })
    }

    fn key(&self) -> ReferenceKey {
        match self {
            Self::Root => MountAnchor::ROOT_KEY,
            Self::Named { entry, .. } => ReferenceKey::Entry(*entry),
            Self::Native { key, .. } => key.clone(),
        }
    }

    fn legacy_key(&self) -> Option<ReferenceKey> {
        match self {
            Self::Root => None,
            Self::Named {
                directory, name, ..
            } => Some(ReferenceKey::LegacySlot(Some(*directory), name.clone())),
            Self::Native {
                directory,
                name,
                key,
                ..
            } => {
                let legacy = ReferenceKey::LegacySlot(Some(*directory), name.clone());
                (key != &legacy).then_some(legacy)
            }
        }
    }

    pub(super) fn is_covered_locked(&self, mount: &Mountpoint) -> bool {
        let children = mount.children.lock();
        children.contains_key(&self.key())
            || self
                .legacy_key()
                .is_some_and(|key| children.contains_key(&key))
    }

    fn into_slots(self) -> impl Iterator<Item = CoverSlot> {
        let key = self.key();
        let name = match self {
            Self::Root => None,
            Self::Named {
                directory, name, ..
            }
            | Self::Native {
                directory, name, ..
            } => Some(CoverSlot::Name(directory, name)),
        };
        core::iter::once(CoverSlot::Entry(key)).chain(name)
    }
}

/// The actual occupied cover chain of a held backing directory. None of its
/// roots replace the caller's selected location or supply a path descent.
#[derive(Clone)]
pub(super) struct ObservedStartCover {
    slot: TerminalStartCover,
    children: Vec<Arc<Mountpoint>>,
}

impl ObservedStartCover {
    pub(super) fn capture_locked(
        start: &Location,
        slot: TerminalStartCover,
        topology: &mut TopologyUpdate<'_>,
    ) -> Result<Self, TerminalSlotError> {
        let children = Self::children_locked(start, &slot, topology)?;
        Ok(Self { slot, children })
    }

    pub(super) fn matches_slot(&self, slot: &TerminalStartCover) -> bool {
        &self.slot == slot
    }

    fn children_locked(
        start: &Location,
        slot: &TerminalStartCover,
        topology: &mut TopologyUpdate<'_>,
    ) -> Result<Vec<Arc<Mountpoint>>, TerminalSlotError> {
        let mut parent = start.mountpoint().clone();
        let mut covered = start.entry().clone();
        let mut key = slot.key();
        let mut chain = Vec::new();
        loop {
            let child = {
                let children = parent.children.lock();
                if chain.is_empty()
                    && slot
                        .legacy_key()
                        .is_some_and(|key| children.contains_key(&key))
                {
                    return Err(TerminalSlotError::Unsupported);
                }
                children.get(&key).cloned()
            };
            let Some(child) = child else {
                return if chain.is_empty() {
                    Err(TerminalSlotError::Unsupported)
                } else {
                    Ok(chain)
                };
            };
            topology.keep_mount(&child);
            let Some((containing, anchor)) = child.binding() else {
                return Err(TerminalSlotError::Reobserve);
            };
            topology.keep_mount(&containing);
            let named_matches = match slot {
                TerminalStartCover::Named {
                    directory, name, ..
                }
                | TerminalStartCover::Native {
                    directory, name, ..
                } if chain.is_empty() => {
                    anchor.directory_id() == Some(*directory)
                        && anchor.name() == Some(name.as_ref())
                }
                _ => anchor.name().is_none(),
            };
            if !Arc::ptr_eq(&parent, &containing)
                || anchor.key() != &key
                || !anchor.covered.ptr_eq(&covered)
                || !named_matches
                || child.active_uses.lock().normally_unmounted
            {
                return Err(TerminalSlotError::Reobserve);
            }
            if !child.root.is_dir() || child.relations.lock().detached_owner {
                return Err(TerminalSlotError::Unsupported);
            }
            covered = child.root.clone();
            parent = child.clone();
            key = MountAnchor::ROOT_KEY;
            chain.push(child);
        }
    }

    pub(super) fn lineage_locked(
        &self,
        root: &Arc<Mountpoint>,
        start: &Location,
        topology: &mut TopologyUpdate<'_>,
    ) -> Result<(), TerminalSlotError> {
        // Only the root-cover case hides the selected mount's own lineage.
        // Validate from the actually attached top, not a reconstructed alias.
        let mount = if self.slot == TerminalStartCover::Root {
            self.children.last().expect("occupied cover chain")
        } else {
            start.mountpoint()
        };
        TerminalRelations::visible_lineage(root, mount, topology, |_| {}).map(|_| ())
    }

    fn check_locked(
        &self,
        start: &Location,
        topology: &mut TopologyUpdate<'_>,
    ) -> Result<(), TerminalSlotError> {
        match Self::children_locked(start, &self.slot, topology) {
            Ok(children)
                if children.len() == self.children.len()
                    && children
                        .iter()
                        .zip(&self.children)
                        .all(|(a, b)| Arc::ptr_eq(a, b)) => {}
            Ok(_) | Err(TerminalSlotError::Unsupported) => {
                return Err(TerminalSlotError::Reobserve);
            }
            Err(error) => return Err(error),
        }
        if self
            .children
            .iter()
            .any(|child| child.relations.lock().unmount_intents != 0)
        {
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
    /// Only an already-validated actual walk may reuse these physical
    /// reservations; this is not permission to skip a fresh role's topology.
    pub(super) fn protects_name(
        &self,
        parent: &Location,
        name: &str,
        expected: Option<&Location>,
    ) -> bool {
        let contains = |wanted: &CoverSlot| {
            self.covers
                .iter()
                .any(|(mount, slot)| Arc::ptr_eq(mount, parent.mountpoint()) && slot == wanted)
        };
        contains(&CoverSlot::Name(parent.entry().id(), name.into()))
            && expected.is_none_or(|entry| contains(&CoverSlot::Entry(entry.mount_key())))
    }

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
        let held_root = match &start {
            Some(TerminalStartRelation::Covered(location, proof))
                if proof.slot == TerminalStartCover::Root =>
            {
                Some((location.mountpoint(), &proof.children[0]))
            }
            _ => None,
        };
        let lineage = Self::lineage_locked(&root, mount, held_root, topology, |uncovered| {
            covers.push((uncovered.clone(), CoverSlot::Entry(MountAnchor::ROOT_KEY)));
        })?;

        // Upward edges may not belong to the final mount lineage. Reserve
        // the actual visited edges and slots independently of any descent.
        let mut ascent_mounts = Vec::new();
        for ascent in &trace.ascents {
            Self::check_ascent_locked(ascent, topology)?;
            for edge in &ascent.edges {
                ascent_mounts.push(edge.child.clone());
                ascent_mounts.push(edge.parent.clone());
                covers.extend(
                    CoverSlot::at_anchor(&edge.anchor).map(|slot| (edge.parent.clone(), slot)),
                );
                covers.push((edge.child.clone(), CoverSlot::Entry(MountAnchor::ROOT_KEY)));
            }
        }
        let mut covered_mounts = Vec::new();
        let mut parent_is_covered_start = false;
        match start {
            Some(TerminalStartRelation::SelectedMountRoot(start_mount)) => {
                if !lineage
                    .iter()
                    .chain(&ascent_mounts)
                    .any(|mount| Arc::ptr_eq(mount, start_mount))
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
                for child in &proof.children {
                    covers.push((child.clone(), CoverSlot::Entry(MountAnchor::ROOT_KEY)));
                    covered_mounts.push(child.clone());
                }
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
        mounts.extend(covered_mounts);
        mounts.extend(ascent_mounts);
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
            if binding.ascent.is_some() {
                // Its occupied native anchor slot was validated above, and
                // must not be mistaken for an uncovered downward component.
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
        uncovered_root: impl FnMut(&Arc<Mountpoint>),
    ) -> Result<Vec<Arc<Mountpoint>>, TerminalSlotError> {
        Self::lineage_locked(root, mount, None, topology, uncovered_root)
    }

    fn lineage_locked(
        root: &Arc<Mountpoint>,
        mount: &Arc<Mountpoint>,
        held_root: Option<(&Arc<Mountpoint>, &Arc<Mountpoint>)>,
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
                        && !held_root.is_some_and(|(held, child)| {
                            Arc::ptr_eq(held, &current) && Arc::ptr_eq(child, covering)
                        })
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
        // The caller reserves every visited edge and attachment slot.
        // Replay also retains the final native binding for unpaired ascent.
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
