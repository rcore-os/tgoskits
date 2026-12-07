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
    /// Maps the covered dentry into a receiver's view of the same filesystem.
    /// A partial bind receives only descendants of its root, including equality
    /// for file roots. Independent generic peers retain relative path mapping.
    fn propagation_entry(
        source: &Location,
        receiver: &Self,
        relative_path: &[String],
    ) -> VfsResult<Option<DirEntry>> {
        let components;
        let path = if Arc::ptr_eq(
            &source.mountpoint().filesystem_state,
            &receiver.filesystem_state,
        ) {
            let receiver_key = receiver.root.key();
            let mut ancestor = source.entry.clone();
            let mut suffix = Vec::new();
            loop {
                if ancestor.ptr_eq(&receiver.root) {
                    return Ok(Some(source.entry.clone()));
                }
                // Root wrappers may reconstruct the same reference. The VFS
                // reference key identifies its parent and name; inode identity
                // additionally distinguishes an unlinked and recreated entry.
                // Inode equality alone would wrongly merge hard-link names.
                if ancestor.key() == receiver_key && ancestor.inode() == receiver.root.inode() {
                    break;
                }
                let Some(parent) = ancestor.parent() else {
                    return Ok(None);
                };
                suffix.push(ancestor.name().to_owned());
                ancestor = parent;
            }
            suffix.reverse();
            components = suffix;
            components.as_slice()
        } else {
            relative_path
        };
        let mut entry = receiver.root.clone();
        for component in path {
            entry = entry.as_dir()?.lookup(component)?;
        }
        Ok(Some(entry))
    }

    pub(super) fn change_propagation_locked(
        self: &Arc<Self>,
        change: MountPropagation,
        recursive: bool,
        topology: &mut TopologyUpdate<'_>,
    ) {
        let mut frontier = vec![self.clone()];
        while let Some(mountpoint) = frontier.pop() {
            topology.defer_mount(mountpoint.clone());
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
    fn relative_path_from_mount_root(
        location: &Location,
        topology: &mut TopologyUpdate<'_>,
    ) -> VfsResult<Vec<String>> {
        let mut components = Vec::new();
        let mut current = location.clone();
        topology.defer_location(current.clone());
        while !current.is_root_of_mount() {
            components.push(current.name().into_owned());
            current = current.parent().ok_or(VfsError::InvalidInput)?;
            topology.defer_location(current.clone());
        }
        components.reverse();
        Ok(components)
    }

    pub(super) fn corresponding_child(
        parent: &Arc<Self>,
        source_location: &Location,
        topology: &mut TopologyUpdate<'_>,
    ) -> VfsResult<Option<Arc<Self>>> {
        let source_path = Self::relative_path_from_mount_root(source_location, topology)?;
        for child in parent.children() {
            topology.defer_mount(child.clone());
            let Some(location) = child.location_locked(topology) else {
                continue;
            };
            if Self::relative_path_from_mount_root(&location, topology)? == source_path {
                return Ok(Some(child));
            }
        }
        Ok(None)
    }

    pub(super) fn rebuild_cloned_relations(
        clones: &[(Arc<Self>, Arc<Self>)],
        mode: MountNamespaceCloneMode,
        topology: &mut TopologyUpdate<'_>,
    ) {
        for (source, cloned) in clones {
            topology.defer_mount(source.clone());
            topology.defer_mount(cloned.clone());
            if source.is_shared() {
                if mode == MountNamespaceCloneMode::SlaveAndLock {
                    *cloned.propagation.lock() = PropagationType::Private;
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
        self.propagation() == PropagationType::Shared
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
        self.propagation() == PropagationType::Unbindable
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
        *self.propagation.lock() = PropagationType::Private;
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
            *self.propagation.lock() = PropagationType::Unbindable;
        }
    }

    fn set_unbindable_locked(self: &Arc<Self>, topology: &mut TopologyUpdate<'_>) {
        self.set_private_locked(topology);
        *self.propagation.lock() = PropagationType::Unbindable;
    }

    fn set_propagation(self: &Arc<Self>, change: MountPropagation, recursive: bool) {
        let mut topology = TopologyUpdate::new(self.domain());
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
        let mut topology = TopologyUpdate::new(self.domain());
        self.join_shared_group_locked(source, &mut topology);
        self.domain().topology_changed();
        Ok(())
    }

    /// Resolves every destination before the topology transaction publishes any mount.
    pub(super) fn plan_child_propagation(
        source_location: &Location,
        child: &Arc<Self>,
        topology: &mut TopologyUpdate<'_>,
    ) -> VfsResult<Vec<Location>> {
        let source_parent = source_location.mountpoint();
        if !source_parent.is_shared() {
            return Ok(Vec::new());
        }
        let path_components = Self::relative_path_from_mount_root(source_location, topology)?;
        let source_tree: HashSet<_> = child
            .walk_tree()
            .into_iter()
            .map(|(_, _, mount)| mount.mount_id())
            .collect();

        // Walk the entire downstream propagation graph so the child reaches
        // slaves-of-peers and slaves-of-slaves too. Linux requires transitive
        // forwarding along slave chains (A shared -> B slave -> C slave must
        // deliver to C). Shared peer groups are cliques, so a `mount_id`-keyed
        // visited set is mandatory to stop peers from echoing the event back.
        let mut visited: HashSet<u64> = HashSet::new();
        visited.insert(source_parent.mount_id());
        let mut frontier: Vec<Arc<Self>> = source_parent.propagation_targets(topology);

        let mut destinations = Vec::new();
        while let Some(target_parent) = frontier.pop() {
            if !visited.insert(target_parent.mount_id()) {
                continue;
            }

            frontier.extend(target_parent.propagation_targets(topology));
            // New source nodes and anonymous handle trees are not receiving
            // namespaces. They may already share their original peer group.
            if source_tree.contains(&target_parent.mount_id())
                || target_parent.is_anonymous_tree_locked(topology)
            {
                continue;
            }
            let Some(entry) =
                Self::propagation_entry(source_location, &target_parent, &path_components)?
            else {
                continue;
            };
            if entry.is_dir() != child.root.is_dir() {
                return Err(VfsError::NotADirectory);
            }
            let location = Location::new(target_parent, entry);
            topology.defer_location(location.clone());
            if location.is_mountpoint() {
                return Err(VfsError::ResourceBusy);
            }
            destinations.push(location);
        }
        if !destinations.is_empty() {
            Self::validate_bind_copy_locked(&child.root_location(), true, topology)?;
        }
        Ok(destinations)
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
    pub(super) fn publish_child_propagation(
        child: &Arc<Self>,
        mut destinations: Vec<Location>,
        topology: &mut TopologyUpdate<'_>,
    ) {
        let source_parent = child
            .location_locked(topology)
            .expect("a published child has a parent")
            .mountpoint()
            .clone();
        if !source_parent.is_shared() {
            return;
        }
        // Even a singleton shared parent makes the newly attached tree shared.
        child.change_propagation_locked(MountPropagation::Shared, true, topology);
        if destinations.is_empty() {
            return;
        }
        // Every receiver was resolved and checked before the first publication.
        // Process upstream groups first so each slave copy has one real master.
        destinations.sort_by_key(|location| location.mountpoint().propagation_depth(topology));
        let source_owner = source_parent.owner_scope_locked(topology);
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
                let mut upstream = parent.master_locked(topology);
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
                    upstream = master.master_locked(topology);
                }
                (
                    found.unwrap_or_else(|| child.clone()),
                    MountNamespaceCloneMode::SlaveAndLock,
                )
            };
            let propagated = Self::clone_shallow(&source, Some(location.clone()));
            topology.defer_mount(propagated.clone());
            let mut cloned = vec![(source.clone(), propagated.clone())];
            Self::clone_children_from(&source, &propagated, true, None, &mut cloned, topology);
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
                .insert(location.entry.key(), propagated.clone());
            topology.changed_at(parent);
            copies.push((parent.clone(), propagated));
        }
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
