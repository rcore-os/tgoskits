use hashbrown::HashSet;

use super::{admission::CoverIntent, *};

struct AttachmentSite {
    parent: Arc<Mountpoint>,
    anchor: Arc<MountAnchor>,
    containing: Option<(Option<Arc<Mountpoint>>, Arc<MountAnchor>)>,
}

impl AttachmentSite {
    fn capture_locked(target: &Location) -> VfsResult<Self> {
        let parent = target.mountpoint();
        if parent.active_uses.lock().normally_unmounted {
            return Err(VfsError::NotFound);
        }
        let anchor = MountAnchor::capture(target)?;
        parent.check_cover_locked(&anchor)?;
        if parent.children.lock().contains_key(anchor.key()) {
            return Err(VfsError::ResourceBusy);
        }
        Ok(Self {
            parent: parent.clone(),
            anchor,
            containing: parent
                .mount_anchor()
                .map(|anchor| (anchor.parent.upgrade(), anchor)),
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
            // mounting into that tree without treating it as terminal-admitted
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

    fn capture_locked(source: &Location) -> VfsResult<Option<Self>> {
        let source_parent = source.mountpoint();
        if !source_parent.is_shared() {
            return Ok(None);
        }
        let path_components = Mountpoint::relative_path_from_mount_root(source)?;

        // Forward along every downstream edge, including slaves-of-slaves,
        // but never visit a shared peer or the source twice.
        let mut visited = HashSet::new();
        visited.insert(source_parent.mount_id());
        let mut frontier = source_parent.propagation_targets();
        let mut parents = Vec::new();
        while let Some(parent) = frontier.pop() {
            if visited.insert(parent.mount_id()) {
                frontier.extend(parent.propagation_targets());
                parents.push(parent);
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
            let mut entry = parent.root.clone();
            for component in &self.path_components {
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

    pub(super) fn rebuild_cloned_relations(clones: &[(Arc<Self>, Arc<Self>)]) {
        for (source, cloned) in clones {
            if source.is_shared() {
                cloned.join_shared_group_locked(source);
            }
        }

        // Joining a shared group clears the clone's previous propagation
        // relations. Rebuild slave edges only after every shared clone has
        // joined its group so traversal order cannot remove an attached slave.
        for (source, cloned) in clones {
            if !source.is_slave() {
                continue;
            }
            let masters: Vec<_> = source
                .masters
                .lock()
                .iter()
                .filter_map(Weak::upgrade)
                .collect();
            for master in masters {
                let cloned_master = clones
                    .iter()
                    .find(|(candidate, _)| Arc::ptr_eq(candidate, &master))
                    .map(|(_, clone)| clone)
                    .unwrap_or(&master);
                Self::attach_master_locked(cloned, cloned_master);
            }
        }
    }

    pub fn is_shared(&self) -> bool {
        self.propagation() == PropagationType::Shared
    }

    pub fn is_slave(&self) -> bool {
        self.propagation() == PropagationType::Slave
    }

    pub fn is_unbindable(&self) -> bool {
        self.propagation() == PropagationType::Unbindable
    }

    fn remove_from_shared_group(self: &Arc<Self>) {
        let peers = Self::prune_relations(&mut self.peers.lock());
        for peer in peers {
            peer.peers.lock().retain(|candidate| {
                candidate
                    .upgrade()
                    .is_some_and(|mountpoint| !Arc::ptr_eq(&mountpoint, self))
            });
        }
        self.peers.lock().clear();
    }

    fn remove_from_masters(self: &Arc<Self>) {
        let masters = Self::prune_relations(&mut self.masters.lock());
        for master in masters {
            master.slaves.lock().retain(|candidate| {
                candidate
                    .upgrade()
                    .is_some_and(|mountpoint| !Arc::ptr_eq(&mountpoint, self))
            });
        }
        self.masters.lock().clear();
    }

    fn remove_slaves(self: &Arc<Self>) {
        let slaves = Self::prune_relations(&mut self.slaves.lock());
        for slave in slaves {
            slave.masters.lock().retain(|candidate| {
                candidate
                    .upgrade()
                    .is_some_and(|mountpoint| !Arc::ptr_eq(&mountpoint, self))
            });
        }
        self.slaves.lock().clear();
    }

    pub(super) fn leave_propagation_relations_locked(self: &Arc<Self>) {
        self.remove_from_shared_group();
        self.remove_from_masters();
        self.remove_slaves();
    }

    fn prune_relations(relations: &mut Vec<Weak<Self>>) -> Vec<Arc<Self>> {
        let mut live = Vec::new();
        relations.retain(|relation| {
            let Some(mountpoint) = relation.upgrade() else {
                return false;
            };
            if live
                .iter()
                .any(|candidate| Arc::ptr_eq(candidate, &mountpoint))
            {
                return false;
            }
            live.push(mountpoint);
            true
        });
        live
    }

    fn add_relation(relations: &mut Vec<Weak<Self>>, mountpoint: &Arc<Self>) {
        let live = Self::prune_relations(relations);
        if !live
            .iter()
            .any(|candidate| Arc::ptr_eq(candidate, mountpoint))
        {
            relations.push(Arc::downgrade(mountpoint));
        }
    }

    fn has_relation(relations: &RawSpinLock<Vec<Weak<Self>>>, mountpoint: &Arc<Self>) -> bool {
        relations
            .lock()
            .iter()
            .filter_map(Weak::upgrade)
            .any(|candidate| Arc::ptr_eq(&candidate, mountpoint))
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

    pub(super) fn attach_master_locked(slave: &Arc<Self>, master: &Arc<Self>) {
        Self::add_relation(&mut slave.masters.lock(), master);
        Self::add_relation(&mut master.slaves.lock(), slave);
        debug_assert!(Self::has_relation(&slave.masters, master));
        debug_assert!(Self::has_relation(&master.slaves, slave));
    }

    pub(super) fn set_shared_locked(self: &Arc<Self>) {
        self.leave_propagation_relations_locked();
        *self.propagation.lock() = PropagationType::Shared;
        if self.peer_group_id.load(Ordering::Acquire) == 0 {
            self.peer_group_id.store(
                self.domain()
                    .next_peer_group
                    .fetch_add(1, Ordering::Relaxed),
                Ordering::Release,
            );
        }
    }

    fn set_private_locked(self: &Arc<Self>) {
        self.leave_propagation_relations_locked();
        *self.propagation.lock() = PropagationType::Private;
        self.peer_group_id.store(0, Ordering::Release);
    }

    fn set_slave_locked(self: &Arc<Self>) {
        let mut masters = Vec::new();
        if self.is_shared() {
            masters.extend(self.peers.lock().iter().filter_map(Weak::upgrade));
        }

        self.leave_propagation_relations_locked();
        *self.propagation.lock() = PropagationType::Slave;
        self.peer_group_id.store(0, Ordering::Release);
        for master in masters {
            Self::attach_master_locked(self, &master);
        }
    }

    fn set_unbindable_locked(self: &Arc<Self>) {
        self.leave_propagation_relations_locked();
        *self.propagation.lock() = PropagationType::Unbindable;
        self.peer_group_id.store(0, Ordering::Release);
    }

    fn set_propagation_locked(self: &Arc<Self>, propagation: PropagationType) {
        match propagation {
            PropagationType::Private => self.set_private_locked(),
            PropagationType::Shared => self.set_shared_locked(),
            PropagationType::Slave => self.set_slave_locked(),
            PropagationType::Unbindable => self.set_unbindable_locked(),
        }
    }

    fn set_propagation_recursive_locked(self: &Arc<Self>, propagation: PropagationType) {
        let mut frontier = vec![self.clone()];
        while let Some(mountpoint) = frontier.pop() {
            mountpoint.set_propagation_locked(propagation);
            frontier.extend(mountpoint.children());
        }
    }

    fn set_propagation(self: &Arc<Self>, propagation: PropagationType, recursive: bool) {
        let mut topology = TopologyUpdate::new(self.domain());
        if recursive {
            self.set_propagation_recursive_locked(propagation);
        } else {
            self.set_propagation_locked(propagation);
        }
        self.domain().topology_changed();
        topology.changed_at(self);
    }

    pub fn set_shared(self: &Arc<Self>) {
        self.set_propagation(PropagationType::Shared, false);
    }

    /// Makes this mount and every descendant mount shared.
    pub fn set_shared_recursive(self: &Arc<Self>) {
        self.set_propagation(PropagationType::Shared, true);
    }

    pub fn set_private(self: &Arc<Self>) {
        self.set_propagation(PropagationType::Private, false);
    }

    /// Makes this mount and every descendant mount private.
    pub fn set_private_recursive(self: &Arc<Self>) {
        self.set_propagation(PropagationType::Private, true);
    }

    pub fn set_slave(self: &Arc<Self>) {
        self.set_propagation(PropagationType::Slave, false);
    }

    /// Makes this mount and every descendant mount a slave mount.
    pub fn set_slave_recursive(self: &Arc<Self>) {
        self.set_propagation(PropagationType::Slave, true);
    }

    pub fn set_unbindable(self: &Arc<Self>) {
        self.set_propagation(PropagationType::Unbindable, false);
    }

    /// Makes this mount and every descendant mount unbindable.
    pub fn set_unbindable_recursive(self: &Arc<Self>) {
        self.set_propagation(PropagationType::Unbindable, true);
    }

    pub(super) fn join_shared_group_locked(self: &Arc<Self>, source: &Arc<Self>) {
        let mut group = vec![source.clone()];
        group.extend(Self::prune_relations(&mut source.peers.lock()));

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
        let _topology = self.domain().topology.lock();
        self.join_shared_group_locked(source);
        self.domain().topology_changed();
        Ok(())
    }

    pub(super) fn mount_fresh(
        target: &Location,
        prepare_backend: impl FnOnce() -> Arc<Self>,
    ) -> VfsResult<Arc<Self>> {
        let domain = target.mountpoint().domain();
        target.check_is_dir()?;
        let snapshot;
        {
            let mut topology = TopologyUpdate::new(domain);
            topology.pin_lineage(target.mountpoint());
            // Fail before lookup or backend preparation when the source
            // slot is already protected by terminal admission.
            AttachmentSite::capture_locked(target)?;
            snapshot = PropagationSnapshot::capture_locked(target)?;
        }
        let targets = snapshot
            .as_ref()
            .map(|snapshot| snapshot.resolve(target, true));
        let source;
        let destinations;
        let _intent;
        {
            let mut topology = TopologyUpdate::new(domain);
            topology.pin_lineage(target.mountpoint());
            if snapshot
                .as_ref()
                .is_some_and(|snapshot| domain.topology_version() != snapshot.version)
            {
                return Err(VfsError::ResourceBusy);
            }
            let targets = targets
                .as_ref()
                .map(Result::as_ref)
                .transpose()
                .map_err(|&error| error)?;
            source = AttachmentSite::capture_locked(target)?;
            destinations = Self::capture_destinations_locked(
                targets.map_or(&[], |targets| &targets.destinations),
                &mut topology,
            )?;
            _intent = CoverIntent::register_locked(
                core::iter::once(&source)
                    .chain(&destinations)
                    .map(|site| (&site.parent, site.anchor.as_ref())),
            )?;
        }

        let mount = prepare_backend();
        if !destinations.is_empty() && !mount.root.is_dir() {
            return Err(VfsError::NotADirectory);
        }
        let current_route;
        let mut topology = TopologyUpdate::new(domain);
        current_route = PropagationSnapshot::capture_locked(target)?;
        if !PropagationSnapshot::same_route(snapshot.as_ref(), current_route.as_ref())
            || !core::iter::once(&source)
                .chain(&destinations)
                .all(AttachmentSite::still_vacant_locked)
        {
            return Err(VfsError::ResourceBusy);
        }
        mount.publish_sites_locked(&source, &destinations, &mut topology);
        drop(topology);
        Ok(mount)
    }

    pub(super) fn attach_child(self: &Arc<Self>, target: &Location) -> VfsResult<()> {
        let domain = self.domain();
        let mut topology = TopologyUpdate::new(domain);
        topology.pin_lineage(target.mountpoint());
        self.validate_attachment_locked(target)?;
        let Some(snapshot) = PropagationSnapshot::capture_locked(target)? else {
            return self.publish_attachment_locked(target, &[], &mut topology);
        };
        drop(topology);

        // Lookup may run filesystem or device callbacks. Pin only after the
        // lookup; acquiring a pin briefly takes topology for mount-use admission.
        let targets = snapshot.resolve(target, self.root.is_dir());
        let mut topology = TopologyUpdate::new(domain);
        // All topology writers advance the version under this mutex. It
        // covers mount relations, not mutations of backing directory names.
        // Drop the guard before the prepared pins and graph owners.
        if domain.topology_version() != snapshot.version {
            return Err(VfsError::ResourceBusy);
        }
        let targets = targets.as_ref().map_err(|&error| error)?;
        topology.pin_lineage(target.mountpoint());
        self.validate_attachment_locked(target)?;
        self.publish_attachment_locked(target, &targets.destinations, &mut topology)
    }

    fn validate_attachment_locked(self: &Arc<Self>, target: &Location) -> VfsResult<()> {
        self.check_terminal_edge_locked()?;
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
                AttachmentSite::capture_locked(location)
            })
            .collect()
    }

    fn publish_attachment_locked(
        self: &Arc<Self>,
        target: &Location,
        destinations: &[PinnedLocation],
        topology: &mut TopologyUpdate<'_>,
    ) -> VfsResult<()> {
        let source = AttachmentSite::capture_locked(target)?;
        let destinations = Self::capture_destinations_locked(destinations, topology)?;
        self.publish_sites_locked(&source, &destinations, topology);
        Ok(())
    }

    fn publish_sites_locked(
        self: &Arc<Self>,
        source: &AttachmentSite,
        destinations: &[AttachmentSite],
        topology: &mut TopologyUpdate<'_>,
    ) {
        self.relations.lock().detached_owner = false;
        let retired = self.anchor.lock().replace(source.anchor.clone());
        topology.retire_anchor(retired);
        source
            .parent
            .children
            .lock()
            .insert(source.anchor.key().clone(), self.clone());
        topology.changed_at(&source.parent);
        for AttachmentSite { parent, anchor, .. } in destinations {
            if !self.is_shared() {
                self.set_shared_locked();
            }
            let propagated = Self::clone_shallow(self, Some(anchor.clone()));
            if parent.is_slave() {
                *propagated.propagation.lock() = PropagationType::Slave;
                propagated.peer_group_id.store(0, Ordering::Release);
                Self::attach_master_locked(&propagated, self);
            } else {
                propagated.join_shared_group_locked(self);
            }
            parent
                .children
                .lock()
                .insert(anchor.key().clone(), propagated);
            topology.changed_at(parent);
        }
        self.domain().topology_changed();
    }

    pub(super) fn propagation_targets(self: &Arc<Self>) -> Vec<Arc<Self>> {
        let mut targets: Vec<_> = self.peers.lock().iter().filter_map(Weak::upgrade).collect();
        targets.extend(self.slaves.lock().iter().filter_map(Weak::upgrade));
        targets
    }
}
