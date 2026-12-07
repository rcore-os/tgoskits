use hashbrown::HashSet;

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnmountKind {
    Normal,
    Detach,
}

pub(super) enum RetireTree {
    NamespaceLazy,
    AnonymousConnected,
}

/// Failure reported while committing a previously validated unmount plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnmountCommitError {
    /// The selected attachment is locked or no longer belongs to its namespace.
    InvalidAttachment,
    /// The mount topology changed after the plan was created and must be
    /// planned and admitted again.
    TopologyChanged,
    /// A normal unmount target gained a child mount or active use before commit.
    ResourceBusy,
}

impl From<UnmountCommitError> for VfsError {
    fn from(error: UnmountCommitError) -> Self {
        match error {
            UnmountCommitError::InvalidAttachment => VfsError::InvalidInput,
            _ => VfsError::ResourceBusy,
        }
    }
}

#[derive(Debug)]
struct UnmountTarget {
    mountpoint: Arc<Mountpoint>,
    location: Location,
}

#[derive(Debug)]
pub struct UnmountPlan {
    domain: Arc<VfsDomain>,
    kind: UnmountKind,
    topology_version: u64,
    targets: Vec<UnmountTarget>,
    selected: Arc<Mountpoint>,
    namespace: Option<Arc<MountNamespace>>,
}

impl UnmountPlan {
    /// Checks whether the planned attachments can be removed before expensive
    /// preparation. Commit repeats admission while excluding new mount uses.
    pub fn check_admission(&self) -> Result<(), UnmountCommitError> {
        let mut topology = TopologyUpdate::new(&self.domain);
        self.revalidate_targets_locked(&mut topology)
    }

    pub fn targets(&self) -> impl Iterator<Item = &Arc<Mountpoint>> {
        self.targets.iter().map(|target| &target.mountpoint)
    }

    pub fn has_children(&self) -> bool {
        self.targets
            .iter()
            .any(|target| !target.mountpoint.children.lock().is_empty())
    }

    fn has_active_uses(&self) -> bool {
        self.targets()
            .any(|mount| mount.active_uses.lock().users != 0)
    }

    fn has_same_targets(&self, expected: &Self) -> bool {
        self.targets.len() == expected.targets.len()
            && self.targets.iter().all(|target| {
                expected
                    .targets
                    .iter()
                    .any(|other| Arc::ptr_eq(&target.mountpoint, &other.mountpoint))
            })
    }

    fn revalidate_locked(
        &self,
        topology: &mut TopologyUpdate<'_>,
    ) -> Result<(), UnmountCommitError> {
        if self.domain.topology_version() != self.topology_version {
            return Err(UnmountCommitError::TopologyChanged);
        }
        self.revalidate_targets_locked(topology)
    }

    fn revalidate_targets_locked(
        &self,
        topology: &mut TopologyUpdate<'_>,
    ) -> Result<(), UnmountCommitError> {
        if self.selected.mount_locks().contains(MountLocks::ATTACHMENT)
            || self
                .namespace
                .as_ref()
                .is_some_and(|namespace| !namespace.contains_mountpoint_locked(&self.selected))
        {
            return Err(UnmountCommitError::InvalidAttachment);
        }
        for target in &self.targets {
            let Some(location) = target.mountpoint.location_locked(topology) else {
                return Err(UnmountCommitError::TopologyChanged);
            };
            if !location.ptr_eq(&target.location)
                || !location
                    .mountpoint
                    .children
                    .lock()
                    .get(&location.entry.key())
                    .is_some_and(|mount| Arc::ptr_eq(mount, &target.mountpoint))
            {
                return Err(UnmountCommitError::TopologyChanged);
            }
        }
        if self.kind == UnmountKind::Normal && (self.has_children() || self.has_active_uses()) {
            return Err(UnmountCommitError::ResourceBusy);
        }
        Ok(())
    }

    fn commit_locked(&self, topology: &mut TopologyUpdate<'_>) -> Result<(), UnmountCommitError> {
        self.revalidate_locked(topology)?;
        self.detach_targets_locked(topology)
    }

    fn commit_current_locked(
        &self,
        topology: &mut TopologyUpdate<'_>,
    ) -> Result<(), UnmountCommitError> {
        self.revalidate_targets_locked(topology)?;
        self.detach_targets_locked(topology)
    }

    fn detach_targets_locked(
        &self,
        topology: &mut TopologyUpdate<'_>,
    ) -> Result<(), UnmountCommitError> {
        for target in &self.targets {
            let parent_retires = self
                .targets
                .iter()
                .any(|parent| Arc::ptr_eq(&parent.mountpoint, target.location.mountpoint()));
            // Lazy detach leaves locked edges within the retired tree intact.
            // Its selected root is unlocked; only edges to other retiring
            // parents qualify for retention.
            if self.kind == UnmountKind::Detach
                && target
                    .mountpoint
                    .mount_locks()
                    .contains(MountLocks::ATTACHMENT)
                && parent_retires
            {
                continue;
            }
            if !Arc::ptr_eq(&target.mountpoint, &self.selected) && !parent_retires {
                // The upstream removal also removes its propagated counterpart.
                // This is the propagation transaction's unlock, not permission
                // for callers to detach an inherited attachment themselves.
                target
                    .mountpoint
                    .mount_locks
                    .lock()
                    .remove(MountLocks::ATTACHMENT);
            }
            Mountpoint::detach_from_parent_locked(&target.mountpoint, topology)
                .map_err(|_| UnmountCommitError::TopologyChanged)?;
            topology.changed_at(target.location.mountpoint());
            if self.kind == UnmountKind::Normal {
                target.mountpoint.active_uses.lock().normally_unmounted = true;
            }
        }
        for target in &self.targets {
            target
                .mountpoint
                .leave_propagation_relations_locked(topology);
        }
        self.domain.topology_changed();
        Ok(())
    }

    pub fn commit(self) -> Result<(), UnmountCommitError> {
        let mut topology = TopologyUpdate::new(&self.domain);
        self.commit_locked(&mut topology)
    }
}

impl Mountpoint {
    /// Retires an ownerless namespace or anonymous tree. External path leases
    /// keep its connected mounts alive; weak parent edges permit final release.
    pub(super) fn retire_tree_locked(
        self: &Arc<Self>,
        policy: RetireTree,
        topology: &mut TopologyUpdate<'_>,
    ) {
        let mut visited = HashSet::new();
        let mut mounts = Vec::new();
        Self::collect_subtree_child_first(self, &mut visited, &mut mounts);
        for mount in &mounts {
            topology.defer_mount(mount.clone());
        }
        for mount in mounts {
            if matches!(policy, RetireTree::NamespaceLazy)
                && !mount.mount_locks().contains(MountLocks::ATTACHMENT)
                && mount.location_locked(topology).is_some()
            {
                // All members are being retired; only unlocked internal edges
                // may be split, exactly as for a lazy namespace teardown.
                mount
                    .detach_from_parent_locked(topology)
                    .expect("retiring tree retains every validated parent");
            }
            mount.leave_propagation_relations_locked(topology);
        }
        self.domain().topology_changed();
    }

    /// Commits a normal unmount after filesystem callbacks have completed.
    ///
    /// Like Linux's locked checks in `do_umount`, admission is about the
    /// affected mounts, not activity in an unrelated namespace. Validate the
    /// original attachment points and propagation set under one topology
    /// guard before detaching anything. Callbacks run before this guard.
    pub(super) fn commit_normal_after_flush(self: &Arc<Self>, plan: UnmountPlan) -> VfsResult<()> {
        if plan.kind != UnmountKind::Normal {
            return Err(VfsError::InvalidInput);
        }
        {
            let mut topology = TopologyUpdate::new(self.domain());
            plan.revalidate_targets_locked(&mut topology)?;
            if self.domain().topology_version() != plan.topology_version {
                let current_plan = self.plan_unmount_locked(UnmountKind::Normal, &mut topology)?;
                // A changed propagation set has not passed the caller's busy
                // checks and cannot join (or leave) this admitted transaction.
                if !current_plan.has_same_targets(&plan) {
                    return Err(UnmountCommitError::TopologyChanged.into());
                }
            }
            plan.detach_targets_locked(&mut topology)
                .map_err(VfsError::from)?;
        }
        Ok(())
    }

    pub fn plan_unmount(self: &Arc<Self>, kind: UnmountKind) -> VfsResult<UnmountPlan> {
        let mut topology = TopologyUpdate::new(self.domain());
        self.plan_unmount_locked(kind, &mut topology)
    }

    /// Plans removal only for a member of the supplied namespace. Commit
    /// repeats membership and lock admission after filesystem callbacks.
    pub fn plan_unmount_in(
        self: &Arc<Self>,
        namespace: &Arc<MountNamespace>,
        kind: UnmountKind,
    ) -> VfsResult<UnmountPlan> {
        let mut topology = TopologyUpdate::new(self.domain());
        if !namespace.contains_mountpoint_locked(self) {
            return Err(VfsError::InvalidInput);
        }
        let mut plan = self.plan_unmount_locked(kind, &mut topology)?;
        plan.namespace = Some(namespace.clone());
        Ok(plan)
    }

    fn plan_unmount_locked(
        self: &Arc<Self>,
        kind: UnmountKind,
        topology: &mut TopologyUpdate<'_>,
    ) -> VfsResult<UnmountPlan> {
        if self.is_root() || self.mount_locks().contains(MountLocks::ATTACHMENT) {
            return Err(VfsError::InvalidInput);
        }

        let mut visited = HashSet::new();
        let mut mounts = Vec::new();
        Self::collect_corresponding_roots(self, &mut visited, &mut mounts, topology)?;
        let mounts = match kind {
            UnmountKind::Normal => mounts,
            UnmountKind::Detach => {
                visited.clear();
                let mut subtree = Vec::new();
                for root in mounts {
                    Self::collect_subtree_child_first(&root, &mut visited, &mut subtree);
                }
                subtree
            }
        };

        let mut targets = Vec::with_capacity(mounts.len());
        for mountpoint in mounts {
            let location = mountpoint
                .location_locked(topology)
                .ok_or(VfsError::InvalidInput)?;
            targets.push(UnmountTarget {
                mountpoint,
                location,
            });
        }
        let plan = UnmountPlan {
            domain: self.domain().clone(),
            kind,
            topology_version: self.domain().topology_version(),
            targets,
            selected: self.clone(),
            namespace: None,
        };
        if kind == UnmountKind::Normal && (plan.has_children() || plan.has_active_uses()) {
            return Err(VfsError::ResourceBusy);
        }
        Ok(plan)
    }

    fn collect_corresponding_roots(
        mountpoint: &Arc<Self>,
        visited: &mut HashSet<u64>,
        targets: &mut Vec<Arc<Self>>,
        topology: &mut TopologyUpdate<'_>,
    ) -> VfsResult<()> {
        visited.insert(mountpoint.mount_id());
        targets.push(mountpoint.clone());

        let location = mountpoint
            .location_locked(topology)
            .ok_or(VfsError::InvalidInput)?;
        let source_parent = location.mountpoint().clone();
        let mut visited_parents = HashSet::new();
        let mut receiving_parents = Vec::new();
        Self::collect_receiving_parents(
            &source_parent,
            &mut visited_parents,
            &mut receiving_parents,
            topology,
        );
        for parent in receiving_parents {
            if let Some(corresponding) = Self::corresponding_child(&parent, &location, topology)?
                && visited.insert(corresponding.mount_id())
            {
                targets.push(corresponding);
            }
        }
        Ok(())
    }

    fn collect_receiving_parents(
        parent: &Arc<Self>,
        visited: &mut HashSet<u64>,
        receivers: &mut Vec<Arc<Self>>,
        topology: &mut TopologyUpdate<'_>,
    ) {
        if !visited.insert(parent.mount_id()) {
            return;
        }
        for receiver in parent.propagation_targets(topology) {
            receivers.push(receiver.clone());
            Self::collect_receiving_parents(&receiver, visited, receivers, topology);
        }
    }

    fn collect_subtree_child_first(
        mountpoint: &Arc<Self>,
        visited: &mut HashSet<u64>,
        targets: &mut Vec<Arc<Self>>,
    ) {
        if !visited.insert(mountpoint.mount_id()) {
            return;
        }
        for child in mountpoint.children() {
            Self::collect_subtree_child_first(&child, visited, targets);
        }
        targets.push(mountpoint.clone());
    }

    /// Lazily detach this mountpoint and its complete propagation subtree.
    pub fn detach(self: &Arc<Self>) -> VfsResult<()> {
        // Keep detached targets alive until after topology exclusion ends:
        // their final filesystem lease can flush and destroy cached inodes.
        let plan;
        {
            let mut topology = TopologyUpdate::new(self.domain());
            plan = self.plan_unmount_locked(UnmountKind::Detach, &mut topology)?;
            plan.commit_current_locked(&mut topology)?;
        }
        Ok(())
    }

    /// Lazily removes a tree while atomically checking namespace membership.
    pub fn detach_in(self: &Arc<Self>, namespace: &Arc<MountNamespace>) -> VfsResult<()> {
        let plan;
        {
            let mut topology = TopologyUpdate::new(self.domain());
            if !namespace.contains_mountpoint_locked(self) {
                return Err(VfsError::InvalidInput);
            }
            plan = self.plan_unmount_locked(UnmountKind::Detach, &mut topology)?;
            plan.commit_current_locked(&mut topology)?;
        }
        Ok(())
    }

    fn detach_from_parent_locked(
        self: &Arc<Self>,
        topology: &mut TopologyUpdate<'_>,
    ) -> VfsResult<()> {
        let Some(location) = self.location_locked(topology) else {
            return Err(VfsError::InvalidInput);
        };
        if let Some(removed) = location
            .mountpoint
            .children
            .lock()
            .remove(&location.entry.key())
        {
            topology.defer_mount(removed);
        }
        self.set_location_locked(None, topology);
        topology.defer_location(location);
        Ok(())
    }
}
