use hashbrown::HashSet;

use super::*;

/// A requested propagation transition; shared mounts may also have a master.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MountPropagation {
    Private,
    Shared,
    Slave,
    Unbindable,
}

impl Mountpoint {
    pub(super) fn change_propagation_locked(
        self: &Arc<Self>,
        change: MountPropagation,
        recursive: bool,
    ) {
        let mut frontier = vec![self.clone()];
        while let Some(mountpoint) = frontier.pop() {
            match change {
                MountPropagation::Private => mountpoint.set_private_locked(),
                MountPropagation::Shared => mountpoint.set_shared_locked(),
                MountPropagation::Slave => mountpoint.set_slave_locked(),
                MountPropagation::Unbindable => mountpoint.set_unbindable_locked(),
            }
            if recursive {
                frontier.extend(mountpoint.children());
            }
        }
    }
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

    pub(super) fn corresponding_child(
        parent: &Arc<Self>,
        source_location: &Location,
    ) -> VfsResult<Option<Arc<Self>>> {
        let source_path = Self::relative_path_from_mount_root(source_location)?;
        for child in parent.children() {
            let Some(location) = child.location() else {
                continue;
            };
            if Self::relative_path_from_mount_root(&location)? == source_path {
                return Ok(Some(child));
            }
        }
        Ok(None)
    }

    pub(super) fn rebuild_cloned_relations(
        clones: &[(Arc<Self>, Arc<Self>)],
        mode: MountNamespaceCloneMode,
    ) {
        for (source, cloned) in clones {
            if source.is_shared() {
                if mode == MountNamespaceCloneMode::SlaveAndLock {
                    *cloned.propagation.lock() = PropagationType::Private;
                    Self::attach_master_locked(cloned, source);
                } else {
                    cloned.join_shared_group_locked(source);
                }
            }
            if !source.is_shared() || mode == MountNamespaceCloneMode::Preserve {
                // Linux preserves the original master, not its namespace copy.
                if let Some(master) = source.master_locked() {
                    Self::attach_master_locked(cloned, &master);
                }
            }
        }
    }

    fn master_locked(&self) -> Option<Arc<Self>> {
        self.masters.lock().iter().find_map(Weak::upgrade)
    }

    pub fn is_shared(&self) -> bool {
        self.propagation() == PropagationType::Shared
    }

    pub fn is_slave(&self) -> bool {
        self.master_locked().is_some()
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

    pub(super) fn leave_propagation_relations_locked(self: &Arc<Self>) {
        self.set_private_locked();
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
        if Arc::ptr_eq(slave, master) {
            return;
        }
        // A master represents one upstream peer group, never multiple groups.
        slave.remove_from_masters();
        slave.masters.lock().push(Arc::downgrade(master));
        Self::add_relation(&mut master.slaves.lock(), slave);
        debug_assert!(Self::has_relation(&slave.masters, master));
        debug_assert!(Self::has_relation(&master.slaves, slave));
    }

    pub(super) fn set_shared_locked(self: &Arc<Self>) {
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

    fn leave_peer_group_locked(self: &Arc<Self>) -> Option<Arc<Self>> {
        let master = if self.is_shared() {
            Self::prune_relations(&mut self.peers.lock())
                .into_iter()
                .next()
                .or_else(|| self.master_locked())
        } else {
            self.master_locked()
        };
        if self.is_shared() {
            self.remove_from_shared_group();
            self.peer_group_id.store(0, Ordering::Release);
            let slaves = Self::prune_relations(&mut self.slaves.lock());
            for slave in slaves {
                if let Some(master) = &master {
                    Self::attach_master_locked(&slave, master);
                } else {
                    slave.remove_from_masters();
                }
            }
        }
        *self.propagation.lock() = PropagationType::Private;
        master
    }

    fn set_private_locked(self: &Arc<Self>) {
        self.leave_peer_group_locked();
        self.remove_from_masters();
    }

    fn set_slave_locked(self: &Arc<Self>) {
        let unbindable = self.is_unbindable();
        let master = self.leave_peer_group_locked();
        self.remove_from_masters();
        if let Some(master) = master {
            Self::attach_master_locked(self, &master);
        }
        if unbindable {
            *self.propagation.lock() = PropagationType::Unbindable;
        }
    }

    fn set_unbindable_locked(self: &Arc<Self>) {
        self.set_private_locked();
        *self.propagation.lock() = PropagationType::Unbindable;
    }

    fn set_propagation(self: &Arc<Self>, change: MountPropagation, recursive: bool) {
        let mut topology = TopologyUpdate::new(self.domain());
        self.change_propagation_locked(change, recursive);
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

    pub(super) fn join_shared_group_locked(self: &Arc<Self>, source: &Arc<Self>) {
        let mut group = vec![source.clone()];
        group.extend(Self::prune_relations(&mut source.peers.lock()));

        self.remove_from_shared_group();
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
        let _topology = self.domain().topology.lock();
        self.join_shared_group_locked(source);
        self.domain().topology_changed();
        Ok(())
    }

    /// Resolves every destination before the topology transaction publishes any mount.
    pub(super) fn plan_child_propagation(
        source_location: &Location,
        child: &Arc<Self>,
    ) -> VfsResult<Vec<Location>> {
        let source_parent = source_location.mountpoint();
        if !source_parent.is_shared() {
            return Ok(Vec::new());
        }
        let path_components = Self::relative_path_from_mount_root(source_location)?;

        // Walk the entire downstream propagation graph so the child reaches
        // slaves-of-peers and slaves-of-slaves too. Linux requires transitive
        // forwarding along slave chains (A shared -> B slave -> C slave must
        // deliver to C). Shared peer groups are cliques, so a `mount_id`-keyed
        // visited set is mandatory to stop peers from echoing the event back.
        let mut visited: HashSet<u64> = HashSet::new();
        visited.insert(source_parent.mount_id());
        let mut frontier: Vec<Arc<Self>> = source_parent.propagation_targets();

        let mut destinations = Vec::new();
        while let Some(target_parent) = frontier.pop() {
            if !visited.insert(target_parent.mount_id()) {
                continue;
            }

            frontier.extend(target_parent.propagation_targets());
            let mut entry = target_parent.root.clone();
            for component in &path_components {
                entry = entry.as_dir()?.lookup(component)?;
            }
            if entry.is_dir() != child.root.is_dir() {
                return Err(VfsError::NotADirectory);
            }
            let location = Location::new(target_parent, entry);
            if location.is_mountpoint() {
                return Err(VfsError::ResourceBusy);
            }
            destinations.push(location);
        }
        if !destinations.is_empty() {
            Self::validate_bind_copy_locked(&child.root_location(), true)?;
        }
        Ok(destinations)
    }

    fn propagation_depth(&self) -> usize {
        let mut visited = HashSet::new();
        let mut current = self.master_locked();
        while let Some(master) = current {
            if !visited.insert(master.mount_id()) {
                break;
            }
            current = master.master_locked();
        }
        visited.len()
    }

    /// Publishes the validated copies while the topology lock is still held.
    pub(super) fn publish_child_propagation(
        child: &Arc<Self>,
        mut destinations: Vec<Location>,
        topology: &mut TopologyUpdate<'_>,
    ) {
        let source_parent = child
            .location()
            .expect("a published child has a parent")
            .mountpoint()
            .clone();
        if !source_parent.is_shared() {
            return;
        }
        // Even a singleton shared parent makes the newly attached tree shared.
        child.change_propagation_locked(MountPropagation::Shared, true);
        if destinations.is_empty() {
            return;
        }
        // Every receiver was resolved and checked before the first publication.
        // Process upstream groups first so each slave copy has one real master.
        destinations.sort_by_key(|location| location.mountpoint().propagation_depth());
        let source_owner = source_parent.owner_scope_locked();
        let mut copies = vec![(source_parent, child.clone())];
        for location in destinations {
            let parent = location.mountpoint();
            let peer_copy = if parent.is_shared() {
                copies
                    .iter()
                    .find(|(existing, _)| {
                        existing.is_shared() && existing.peer_group_id() == parent.peer_group_id()
                    })
                    .map(|(_, copy)| copy.clone())
            } else {
                None
            };
            let (source, mode) = if let Some(peer) = peer_copy {
                (peer, MountNamespaceCloneMode::Preserve)
            } else {
                let mut upstream = parent.master_locked();
                let mut found = None;
                while let Some(master) = upstream {
                    found = copies
                        .iter()
                        .find(|(existing, _)| {
                            Arc::ptr_eq(existing, &master)
                                || master.is_shared()
                                    && existing.is_shared()
                                    && existing.peer_group_id() == master.peer_group_id()
                        })
                        .map(|(_, copy)| copy.clone());
                    if found.is_some() {
                        break;
                    }
                    upstream = master.master_locked();
                }
                (
                    found.unwrap_or_else(|| child.clone()),
                    MountNamespaceCloneMode::SlaveAndLock,
                )
            };
            let propagated = Self::clone_shallow(&source, Some(location.clone()));
            let mut cloned = vec![(source.clone(), propagated.clone())];
            Self::clone_children_from(&source, &propagated, true, None, &mut cloned);
            Self::rebuild_cloned_relations(&cloned, mode);
            if parent.is_shared() {
                propagated.change_propagation_locked(MountPropagation::Shared, true);
            }
            let receiver_owner = parent.owner_scope_locked();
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
                .insert(location.entry.key(), propagated.clone());
            topology.changed_at(parent);
            copies.push((parent.clone(), propagated));
        }
    }

    pub(super) fn propagation_targets(self: &Arc<Self>) -> Vec<Arc<Self>> {
        let mut targets: Vec<_> = self.peers.lock().iter().filter_map(Weak::upgrade).collect();
        targets.extend(self.slaves.lock().iter().filter_map(Weak::upgrade));
        targets
    }
}
