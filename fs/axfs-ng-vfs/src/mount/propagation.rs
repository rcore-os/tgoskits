use hashbrown::HashSet;

use super::{admission::CoverIntent, *};

impl Mountpoint {
    pub(super) fn mount_fresh(
        target: &Location,
        namespace: Option<&MountNamespace>,
        prepare_backend: impl FnOnce() -> Arc<Self>,
    ) -> VfsResult<Arc<Self>> {
        target.check_is_dir()?;
        let reservation = MountReservation::prepare(target)?;
        let mount = prepare_backend();
        reservation.validate_backend(&mount)?;

        // Retain route owners until after the topology guard drops, including on error.
        let current_route;
        {
            let mut topology = TopologyUpdate::publication(target.mountpoint().domain());
            current_route = PropagationSnapshot::capture_locked(target, &mut topology)?;
            reservation.revalidate(current_route.as_ref())?;
            mount.admit_publication(target, namespace, &reservation.destinations, &mut topology)?;
            mount.publish_sites_locked(
                &reservation.source,
                &reservation.destinations,
                &mut topology,
            );
        }
        Ok(mount)
    }
}

// Release the intent before dropping the anchors, pins and route owners.
struct MountReservation {
    _intent: CoverIntent,
    destinations: Vec<AttachmentSite>,
    source: AttachmentSite,
    _targets: Option<PropagationTargets>,
    snapshot: Option<PropagationSnapshot>,
}

struct AttachmentSite {
    parent: Arc<Mountpoint>,
    anchor: Arc<MountAnchor>,
    containing: Option<(Option<Arc<Mountpoint>>, Arc<MountAnchor>)>,
}

impl MountReservation {
    fn prepare(target: &Location) -> VfsResult<Self> {
        let domain = target.mountpoint().domain();
        let snapshot;
        {
            let mut topology = TopologyUpdate::new(domain);
            topology.pin_lineage(target.mountpoint());
            // Fail before lookup or backend preparation when the source
            // slot is reserved by another attachment.
            AttachmentSite::capture_locked(target, &mut topology)?;
            snapshot = PropagationSnapshot::capture_locked(target, &mut topology)?;
        }
        let resolved = snapshot
            .as_ref()
            .map(|snapshot| snapshot.resolve(target, true))
            .transpose();
        let targets;
        let source;
        let destinations;
        let intent;
        {
            let mut topology = TopologyUpdate::new(domain);
            topology.pin_lineage(target.mountpoint());
            if snapshot
                .as_ref()
                .is_some_and(|snapshot| domain.topology_version() != snapshot.version)
            {
                return Err(VfsError::ResourceBusy);
            }
            targets = resolved?;
            source = AttachmentSite::capture_locked(target, &mut topology)?;
            destinations = Mountpoint::capture_destinations_locked(
                targets
                    .as_ref()
                    .map_or(&[], |targets| &targets.destinations),
                &mut topology,
            )?;
            intent = CoverIntent::register_locked(
                core::iter::once(&source)
                    .chain(&destinations)
                    .map(|site| (&site.parent, site.anchor.as_ref())),
            )?;
        }

        Ok(Self {
            _intent: intent,
            destinations,
            source,
            _targets: targets,
            snapshot,
        })
    }

    fn validate_backend(&self, mount: &Mountpoint) -> VfsResult<()> {
        if !self.destinations.is_empty() && !mount.root.is_dir() {
            return Err(VfsError::NotADirectory);
        }
        Ok(())
    }

    fn revalidate(&self, current: Option<&PropagationSnapshot>) -> VfsResult<()> {
        if !PropagationSnapshot::same_route(self.snapshot.as_ref(), current)
            || !self.sites().all(AttachmentSite::still_vacant_locked)
        {
            return Err(VfsError::ResourceBusy);
        }
        Ok(())
    }

    fn sites(&self) -> impl Iterator<Item = &AttachmentSite> {
        core::iter::once(&self.source).chain(&self.destinations)
    }
}

impl AttachmentSite {
    fn capture_locked(target: &Location, topology: &mut TopologyUpdate<'_>) -> VfsResult<Self> {
        let parent = target.mountpoint();
        if parent.active_uses.lock().normally_unmounted {
            return Err(VfsError::NotFound);
        }
        let anchor = MountAnchor::capture(target)?;
        parent.check_cover_locked(&anchor)?;
        if parent.children.lock().contains_key(anchor.key()) {
            return Err(VfsError::ResourceBusy);
        }
        let containing = parent.mount_anchor().map(|anchor| {
            let mount = anchor.parent.upgrade();
            if let Some(mount) = &mount {
                topology.keep_mount(mount);
            }
            (mount, anchor)
        });
        Ok(Self {
            parent: parent.clone(),
            anchor,
            containing,
        })
    }

    fn still_vacant_locked(&self) -> bool {
        if self.parent.active_uses.lock().normally_unmounted
            || self.parent.children.lock().contains_key(self.anchor.key())
        {
            return false;
        }
        let current = self.parent.mount_anchor();
        match (&self.containing, current.as_ref()) {
            (None, None) => true,
            (Some((Some(mount), expected)), Some(anchor)) if Arc::ptr_eq(expected, anchor) => mount
                .children
                .lock()
                .get(anchor.key())
                .is_some_and(|child| Arc::ptr_eq(child, &self.parent)),
            // A Location can outlive its old mount tree. Preserve ordinary
            // mounting into that tree without assuming current
            // namespace membership. The original weak parent cannot revive.
            (Some((None, expected)), Some(anchor)) => Arc::ptr_eq(expected, anchor),
            _ => false,
        }
    }
}

/// The propagation graph as seen under the domain topology lock. Strong
/// owners prevent captured weak edges from disappearing without a writer.
struct PropagationSnapshot {
    version: u64,
    path_components: Vec<String>,
    parents: Vec<Arc<Mountpoint>>,
}

struct PropagationTargets {
    _source: PinnedLocation,
    destinations: Vec<PinnedLocation>,
}

impl PropagationSnapshot {
    fn same_route(left: Option<&Self>, right: Option<&Self>) -> bool {
        match (left, right) {
            (None, None) => true,
            (Some(left), Some(right)) => {
                left.path_components == right.path_components
                    && left.parents.len() == right.parents.len()
                    && left
                        .parents
                        .iter()
                        .all(|parent| right.parents.iter().any(|other| Arc::ptr_eq(parent, other)))
            }
            _ => false,
        }
    }

    fn capture_locked(
        source: &Location,
        topology: &mut TopologyUpdate<'_>,
    ) -> VfsResult<Option<Self>> {
        let source_parent = source.mountpoint();
        if !source_parent.is_shared() {
            return Ok(None);
        }
        let path_components = Mountpoint::relative_path_from_mount_root(source)?;

        // Forward along every downstream edge, including slaves-of-slaves,
        // but never visit a shared peer or the source twice.
        let mut visited = HashSet::new();
        visited.insert(source_parent.mount_id());
        let mut frontier = source_parent.propagation_targets(topology);
        let mut parents = Vec::new();
        while let Some(parent) = frontier.pop() {
            if visited.insert(parent.mount_id()) {
                frontier.extend(parent.propagation_targets(topology));
                let root = topology.pin_lineage(&parent);
                if !root
                    .as_ref()
                    .unwrap_or(&parent)
                    .anonymous_root
                    .load(Ordering::Acquire)
                {
                    parents.push(parent);
                }
            }
        }
        if parents.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self {
            version: source_parent.domain().topology_version(),
            path_components,
            parents,
        }))
    }

    fn resolve(&self, source: &Location, child_is_dir: bool) -> VfsResult<PropagationTargets> {
        let pin = PinnedLocation::new(source.clone())?;
        let mut destinations = Vec::with_capacity(self.parents.len());
        for parent in &self.parents {
            let Some(path) = parent.receiver_path(source, &self.path_components) else {
                continue;
            };
            let mut entry = parent.root.clone();
            for component in path.iter() {
                entry = entry.as_dir()?.lookup(component)?;
            }
            if entry.is_dir() != child_is_dir {
                return Err(VfsError::NotADirectory);
            }
            let target = Location::new(parent.clone(), entry);
            if target.is_mountpoint() {
                return Err(VfsError::ResourceBusy);
            }
            destinations.push(PinnedLocation::new(target)?);
        }
        Ok(PropagationTargets {
            _source: pin,
            destinations,
        })
    }
}

impl Mountpoint {
    fn relative_path_from_mount_root(location: &Location) -> VfsResult<Vec<String>> {
        let mut components = Vec::new();
        let mut current = location.clone();
        while !current.is_root_of_mount() {
            components.push(current.name().into_owned());
            current = current.parent().ok_or(VfsError::InvalidInput)?;
        }
        components.reverse();
        Ok(components)
    }

    // Shared binds can expose different subtrees of one filesystem. A peer
    // outside the covered entry's ancestry receives no event. Both attach and
    // detach must use the same path relative to the receiving root.
    pub(super) fn receiver_path<'a>(
        &self,
        source: &Location,
        path: &'a [String],
    ) -> Option<Cow<'a, [String]>> {
        let origin = source.mountpoint();
        if !Arc::ptr_eq(&self.filesystem_state, &origin.filesystem_state)
            || self.root.key() == origin.root.key()
        {
            return Some(Cow::Borrowed(path));
        }
        let root = self.root.key();
        let mut suffix = Vec::new();
        let mut entry = source.entry().clone();
        while entry.key() != root {
            suffix.push(entry.name().as_ref().to_owned());
            entry = entry.parent()?;
        }
        suffix.reverse();
        Some(Cow::Owned(suffix))
    }

    pub(super) fn anchor_path(parent: &Arc<Self>, anchor: &MountAnchor) -> VfsResult<Vec<String>> {
        let Some(name) = anchor.name() else {
            return Ok(Vec::new());
        };
        let directory = anchor.directory(parent).ok_or(VfsError::InvalidInput)?;
        let mut components = Self::relative_path_from_mount_root(&directory)?;
        components.push(name.to_owned());
        Ok(components)
    }

    pub(super) fn corresponding_child(
        parent: &Arc<Self>,
        source_path: &[String],
    ) -> VfsResult<Option<Arc<Self>>> {
        for child in parent.children() {
            let Some(anchor) = child.mount_anchor() else {
                continue;
            };
            if Self::anchor_path(parent, &anchor)? == source_path {
                return Ok(Some(child));
            }
        }
        Ok(None)
    }

    pub(super) fn change_propagation_locked(
        self: &Arc<Self>,
        change: MountPropagation,
        recursive: bool,
        topology: &mut TopologyUpdate<'_>,
    ) {
        let mut frontier = vec![self.clone()];
        while let Some(mountpoint) = frontier.pop() {
            topology.keep_mount(&mountpoint);
            match change {
                MountPropagation::Private => mountpoint.set_private_locked(topology),
                MountPropagation::Shared => mountpoint.set_shared_locked(),
                MountPropagation::Slave => mountpoint.set_slave_locked(topology),
                MountPropagation::Unbindable => mountpoint.set_unbindable_locked(topology),
            }
            if recursive {
                frontier.extend(mountpoint.children());
            }
        }
    }
    pub(super) fn rebuild_cloned_relations(
        clones: &[(Arc<Self>, Arc<Self>)],
        mode: MountNamespaceCloneMode,
        topology: &mut TopologyUpdate<'_>,
    ) {
        for (source, cloned) in clones {
            topology.keep_mount(source);
            topology.keep_mount(cloned);
            if source.is_shared() {
                if mode == MountNamespaceCloneMode::SlaveAndLock {
                    *cloned.propagation.lock() = MountPropagation::Private;
                    Self::attach_master_locked(cloned, source, topology);
                } else {
                    cloned.join_shared_group_locked(source, topology);
                }
            }
            if !source.is_shared() || mode == MountNamespaceCloneMode::Preserve {
                // Linux preserves the original master, not its namespace copy.
                if let Some(master) = source.master_locked(topology) {
                    Self::attach_master_locked(cloned, &master, topology);
                }
            }
        }
    }

    fn master_locked(&self, topology: &mut TopologyUpdate<'_>) -> Option<Arc<Self>> {
        let masters = self.masters.lock().clone();
        masters
            .iter()
            .find_map(|master| topology.upgrade_mount(master))
    }

    pub fn is_shared(&self) -> bool {
        self.propagation() == MountPropagation::Shared
    }

    pub fn is_slave(&self) -> bool {
        self.masters
            .lock()
            .iter()
            .any(|master| master.strong_count() != 0)
    }

    /// Returns the upstream peer group for mountinfo under topology exclusion.
    pub fn first_master_peer_group_id(&self) -> Option<u64> {
        let mut topology = TopologyUpdate::new(self.domain());
        let master = self.master_locked(&mut topology)?;
        let group = master.peer_group_id();
        (group != 0).then_some(group)
    }

    pub fn is_unbindable(&self) -> bool {
        self.propagation() == MountPropagation::Unbindable
    }

    fn remove_from_shared_group(self: &Arc<Self>, topology: &mut TopologyUpdate<'_>) {
        let identity = Arc::downgrade(self);
        for peer in Self::live_relations(&self.peers, topology) {
            peer.peers.lock().retain(|candidate| {
                candidate.strong_count() != 0 && !Weak::ptr_eq(candidate, &identity)
            });
        }
        self.peers.lock().clear();
    }

    fn remove_from_masters(self: &Arc<Self>, topology: &mut TopologyUpdate<'_>) {
        let identity = Arc::downgrade(self);
        for master in Self::live_relations(&self.masters, topology) {
            master.slaves.lock().retain(|candidate| {
                candidate.strong_count() != 0 && !Weak::ptr_eq(candidate, &identity)
            });
        }
        self.masters.lock().clear();
    }

    pub(super) fn leave_propagation_relations_locked(
        self: &Arc<Self>,
        topology: &mut TopologyUpdate<'_>,
    ) {
        self.set_private_locked(topology);
    }

    fn prune_relations(relations: &mut Vec<Weak<Self>>) -> Vec<Weak<Self>> {
        let mut live = Vec::new();
        relations.retain(|relation| {
            if relation.strong_count() == 0
                || live
                    .iter()
                    .any(|candidate| Weak::ptr_eq(candidate, relation))
            {
                return false;
            }
            live.push(relation.clone());
            true
        });
        live
    }

    fn live_relations(
        relations: &RawSpinLock<Vec<Weak<Self>>>,
        topology: &mut TopologyUpdate<'_>,
    ) -> Vec<Arc<Self>> {
        let snapshot = Self::prune_relations(&mut relations.lock());
        snapshot
            .iter()
            .filter_map(|relation| topology.upgrade_mount(relation))
            .collect()
    }

    fn add_relation(relations: &mut Vec<Weak<Self>>, mountpoint: &Arc<Self>) {
        let identity = Arc::downgrade(mountpoint);
        let live = Self::prune_relations(relations);
        if !live
            .iter()
            .any(|candidate| Weak::ptr_eq(candidate, &identity))
        {
            relations.push(identity);
        }
    }

    fn has_relation(relations: &RawSpinLock<Vec<Weak<Self>>>, mountpoint: &Arc<Self>) -> bool {
        let identity = Arc::downgrade(mountpoint);
        relations
            .lock()
            .iter()
            .any(|candidate| candidate.strong_count() != 0 && Weak::ptr_eq(candidate, &identity))
    }

    fn attach_peer_locked(left: &Arc<Self>, right: &Arc<Self>) {
        if Arc::ptr_eq(left, right) {
            return;
        }
        Self::add_relation(&mut left.peers.lock(), right);
        Self::add_relation(&mut right.peers.lock(), left);
        debug_assert!(Self::has_relation(&left.peers, right));
        debug_assert!(Self::has_relation(&right.peers, left));
    }

    pub(super) fn attach_master_locked(
        slave: &Arc<Self>,
        master: &Arc<Self>,
        topology: &mut TopologyUpdate<'_>,
    ) {
        if Arc::ptr_eq(slave, master) {
            return;
        }
        slave.remove_from_masters(topology);
        slave.masters.lock().push(Arc::downgrade(master));
        Self::add_relation(&mut master.slaves.lock(), slave);
        debug_assert!(Self::has_relation(&slave.masters, master));
        debug_assert!(Self::has_relation(&master.slaves, slave));
    }

    pub(super) fn set_shared_locked(self: &Arc<Self>) {
        *self.propagation.lock() = MountPropagation::Shared;
        if self.peer_group_id.load(Ordering::Acquire) == 0 {
            self.peer_group_id.store(
                self.domain()
                    .next_peer_group
                    .fetch_add(1, Ordering::Relaxed),
                Ordering::Release,
            );
        }
    }

    fn leave_peer_group_locked(
        self: &Arc<Self>,
        topology: &mut TopologyUpdate<'_>,
    ) -> Option<Arc<Self>> {
        let master = if self.is_shared() {
            Self::live_relations(&self.peers, topology)
                .into_iter()
                .next()
                .or_else(|| self.master_locked(topology))
        } else {
            self.master_locked(topology)
        };
        if self.is_shared() {
            self.remove_from_shared_group(topology);
            self.peer_group_id.store(0, Ordering::Release);
            let slaves = Self::live_relations(&self.slaves, topology);
            for slave in slaves {
                if let Some(master) = &master {
                    Self::attach_master_locked(&slave, master, topology);
                } else {
                    slave.remove_from_masters(topology);
                }
            }
        }
        *self.propagation.lock() = MountPropagation::Private;
        master
    }

    fn set_private_locked(self: &Arc<Self>, topology: &mut TopologyUpdate<'_>) {
        self.leave_peer_group_locked(topology);
        self.remove_from_masters(topology);
    }

    fn set_slave_locked(self: &Arc<Self>, topology: &mut TopologyUpdate<'_>) {
        let unbindable = self.is_unbindable();
        let master = self.leave_peer_group_locked(topology);
        self.remove_from_masters(topology);
        if let Some(master) = master {
            Self::attach_master_locked(self, &master, topology);
        }
        if unbindable {
            *self.propagation.lock() = MountPropagation::Unbindable;
        }
    }

    fn set_unbindable_locked(self: &Arc<Self>, topology: &mut TopologyUpdate<'_>) {
        self.set_private_locked(topology);
        *self.propagation.lock() = MountPropagation::Unbindable;
    }

    fn set_propagation(self: &Arc<Self>, change: MountPropagation, recursive: bool) {
        let mut topology = TopologyUpdate::publication(self.domain());
        self.change_propagation_locked(change, recursive, &mut topology);
        self.domain().topology_changed();
        topology.changed_at(self);
    }

    pub fn set_shared(self: &Arc<Self>) {
        self.set_propagation(MountPropagation::Shared, false);
    }

    /// Makes this mount and every descendant mount shared.
    pub fn set_shared_recursive(self: &Arc<Self>) {
        self.set_propagation(MountPropagation::Shared, true);
    }

    pub fn set_private(self: &Arc<Self>) {
        self.set_propagation(MountPropagation::Private, false);
    }

    /// Makes this mount and every descendant mount private.
    pub fn set_private_recursive(self: &Arc<Self>) {
        self.set_propagation(MountPropagation::Private, true);
    }

    pub fn set_slave(self: &Arc<Self>) {
        self.set_propagation(MountPropagation::Slave, false);
    }

    /// Makes this mount and every descendant mount a slave mount.
    pub fn set_slave_recursive(self: &Arc<Self>) {
        self.set_propagation(MountPropagation::Slave, true);
    }

    pub fn set_unbindable(self: &Arc<Self>) {
        self.set_propagation(MountPropagation::Unbindable, false);
    }

    /// Makes this mount and every descendant mount unbindable.
    pub fn set_unbindable_recursive(self: &Arc<Self>) {
        self.set_propagation(MountPropagation::Unbindable, true);
    }

    pub(super) fn join_shared_group_locked(
        self: &Arc<Self>,
        source: &Arc<Self>,
        topology: &mut TopologyUpdate<'_>,
    ) {
        let mut group = vec![source.clone()];
        group.extend(Self::live_relations(&source.peers, topology));

        self.remove_from_shared_group(topology);
        self.peer_group_id.store(0, Ordering::Release);
        self.set_shared_locked();
        let source_group = source.peer_group_id.load(Ordering::Acquire);
        if source_group != 0 {
            self.peer_group_id.store(source_group, Ordering::Release);
        }
        for member in group {
            Self::attach_peer_locked(self, &member);
        }
    }

    pub fn join_shared_group(self: &Arc<Self>, source: &Arc<Self>) -> VfsResult<()> {
        self.check_domain(source)?;
        let mut topology = TopologyUpdate::publication(self.domain());
        self.join_shared_group_locked(source, &mut topology);
        self.domain().topology_changed();
        Ok(())
    }

    pub(super) fn attach_child(
        self: &Arc<Self>,
        target: &Location,
        namespace: Option<&MountNamespace>,
        attached: Option<&AtomicBool>,
    ) -> VfsResult<()> {
        self.check_domain(target.mountpoint())?;
        let domain = self.domain();
        let mut topology = TopologyUpdate::publication(domain);
        topology.pin_lineage(target.mountpoint());
        self.validate_attachment_locked(target)?;
        let Some(snapshot) = PropagationSnapshot::capture_locked(target, &mut topology)? else {
            return self.publish_attachment_locked(target, namespace, attached, &[], &mut topology);
        };
        drop(topology);

        // Lookup may run filesystem or device callbacks. Pin only after the
        // lookup; acquiring a pin briefly takes topology for mount-use admission.
        let targets = snapshot.resolve(target, self.root.is_dir());
        let mut topology = TopologyUpdate::publication(domain);
        // All topology writers advance the version under this mutex. It
        // covers mount relations, not mutations of backing directory names.
        // Drop the guard before the prepared pins and graph owners.
        if domain.topology_version() != snapshot.version {
            return Err(VfsError::ResourceBusy);
        }
        let targets = targets.as_ref().map_err(|&error| error)?;
        topology.pin_lineage(target.mountpoint());
        self.validate_attachment_locked(target)?;
        self.publish_attachment_locked(
            target,
            namespace,
            attached,
            &targets.destinations,
            &mut topology,
        )
    }

    fn validate_attachment_locked(self: &Arc<Self>, target: &Location) -> VfsResult<()> {
        if self.active_uses.lock().normally_unmounted || !self.is_root() {
            return Err(VfsError::InvalidInput);
        }
        if target.is_mountpoint() {
            return Err(VfsError::ResourceBusy);
        }
        if self.root.is_dir() != target.entry.is_dir() {
            return Err(VfsError::NotADirectory);
        }
        let root = self.root_location();
        let mut current = Some(target.clone());
        while let Some(location) = current {
            if location.ptr_eq(&root) {
                return Err(VfsError::FilesystemLoop);
            }
            current = location.parent();
        }
        Ok(())
    }

    fn capture_destinations_locked(
        destinations: &[PinnedLocation],
        topology: &mut TopologyUpdate<'_>,
    ) -> VfsResult<Vec<AttachmentSite>> {
        destinations
            .iter()
            .map(|pinned| {
                let location = pinned.location();
                topology.pin_lineage(location.mountpoint());
                AttachmentSite::capture_locked(location, topology)
            })
            .collect()
    }

    fn publish_attachment_locked(
        self: &Arc<Self>,
        target: &Location,
        namespace: Option<&MountNamespace>,
        attached: Option<&AtomicBool>,
        destinations: &[PinnedLocation],
        topology: &mut TopologyUpdate<'_>,
    ) -> VfsResult<()> {
        let source = AttachmentSite::capture_locked(target, topology)?;
        let destinations = Self::capture_destinations_locked(destinations, topology)?;
        if attached.is_some_and(|latch| latch.load(Ordering::Acquire)) {
            return Err(VfsError::InvalidInput);
        }
        self.admit_publication(target, namespace, &destinations, topology)?;
        self.publish_sites_locked(&source, &destinations, topology);
        if let Some(latch) = attached {
            self.anonymous_root.store(false, Ordering::Release);
            latch.store(true, Ordering::Release);
        }
        Ok(())
    }

    fn admit_publication(
        self: &Arc<Self>,
        target: &Location,
        namespace: Option<&MountNamespace>,
        destinations: &[AttachmentSite],
        topology: &mut TopologyUpdate<'_>,
    ) -> VfsResult<()> {
        if namespace.is_some_and(|ns| !ns.contains_mountpoint_locked(target.mountpoint())) {
            return Err(VfsError::InvalidInput);
        }
        if !destinations.is_empty() {
            Self::validate_bind_copy_locked(&self.root_location(), true, topology)?;
        }
        let locks = self.visibility_locks_at_locked(target, namespace, topology)?;
        *self.mount_locks.lock() |= locks;
        Ok(())
    }

    fn publish_sites_locked(
        self: &Arc<Self>,
        source: &AttachmentSite,
        destinations: &[AttachmentSite],
        topology: &mut TopologyUpdate<'_>,
    ) {
        let retired = self.anchor.lock().replace(source.anchor.clone());
        topology.retire_anchor(retired);
        source
            .parent
            .children
            .lock()
            .insert(source.anchor.key().clone(), self.clone());
        topology.changed_at(&source.parent);
        self.publish_child_propagation(&source.parent, destinations, topology);
        self.domain().topology_changed();
    }

    fn propagation_depth(&self, topology: &mut TopologyUpdate<'_>) -> usize {
        let mut visited = HashSet::new();
        let mut current = self.master_locked(topology);
        while let Some(master) = current {
            if !visited.insert(master.mount_id()) {
                break;
            }
            current = master.master_locked(topology);
        }
        visited.len()
    }

    /// Publishes the validated copies while the topology lock is still held.
    fn publish_child_propagation(
        self: &Arc<Self>,
        source_parent: &Arc<Self>,
        destinations: &[AttachmentSite],
        topology: &mut TopologyUpdate<'_>,
    ) {
        if !source_parent.is_shared() {
            return;
        }
        // Even a singleton shared parent makes the newly attached tree shared.
        self.change_propagation_locked(MountPropagation::Shared, true, topology);
        if destinations.is_empty() {
            return;
        }
        // Every receiver was resolved and checked before the first publication.
        // Process upstream groups first so each slave copy has one real master.
        let mut destinations: Vec<_> = destinations.iter().collect();
        destinations.sort_by_key(|site| site.parent.propagation_depth(topology));
        let source_owner = source_parent.owner_scope_locked(topology);
        let mut copies = vec![(source_parent.clone(), self.clone())];
        for site in destinations {
            let parent = &site.parent;
            let (source, mode) = parent.propagation_source(self, &copies, topology);
            let propagated = Self::clone_shallow(&source, Some(site.anchor.clone()));
            topology.keep_mount(&propagated);
            let mut cloned = vec![(source.clone(), propagated.clone())];
            Self::clone_children_from(&source, &propagated, true, None, &mut cloned);
            Self::rebuild_cloned_relations(&cloned, mode, topology);
            if parent.is_shared() {
                propagated.change_propagation_locked(MountPropagation::Shared, true, topology);
            }
            let receiver_owner = parent.owner_scope_locked(topology);
            let same_owner = match (&source_owner, &receiver_owner) {
                (Some(source), Some(receiver)) => source.matches(receiver),
                (None, None) => true,
                _ => false,
            };
            if !same_owner {
                propagated.lock_inherited_tree_locked();
            }
            parent
                .children
                .lock()
                .insert(site.anchor.key().clone(), propagated.clone());
            topology.changed_at(parent);
            copies.push((parent.clone(), propagated));
        }
    }

    fn propagation_source(
        self: &Arc<Self>,
        original: &Arc<Self>,
        copies: &MountCopies,
        topology: &mut TopologyUpdate<'_>,
    ) -> (Arc<Self>, MountNamespaceCloneMode) {
        if let Some((_, peer)) = copies.iter().find(|(parent, _)| self.shares_group(parent)) {
            return (peer.clone(), MountNamespaceCloneMode::Preserve);
        }

        let mut upstream = self.master_locked(topology);
        while let Some(master) = upstream {
            if let Some((_, copy)) = copies
                .iter()
                .find(|(parent, _)| Arc::ptr_eq(parent, &master) || master.shares_group(parent))
            {
                return (copy.clone(), MountNamespaceCloneMode::SlaveAndLock);
            }
            upstream = master.master_locked(topology);
        }
        (original.clone(), MountNamespaceCloneMode::SlaveAndLock)
    }

    fn shares_group(&self, other: &Self) -> bool {
        self.is_shared() && other.is_shared() && self.peer_group_id() == other.peer_group_id()
    }

    pub(super) fn propagation_targets(
        self: &Arc<Self>,
        topology: &mut TopologyUpdate<'_>,
    ) -> Vec<Arc<Self>> {
        let mut targets = Self::live_relations(&self.peers, topology);
        targets.extend(Self::live_relations(&self.slaves, topology));
        targets
    }
}
