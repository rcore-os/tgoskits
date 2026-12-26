use hashbrown::HashSet;

use super::*;

/// Policy selected for detaching a mount tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnmountKind {
    /// Detach only when the mount and its propagation set are idle.
    Normal,
    /// Detach the mount and its subtree even while busy.
    Detach,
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
    parent: Arc<Mountpoint>,
    anchor: Arc<MountAnchor>,
}

/// Validated snapshot of the mount attachments selected for removal.
#[derive(Debug)]
pub struct UnmountPlan {
    domain: Arc<VfsDomain>,
    kind: UnmountKind,
    topology_version: u64,
    selected: Arc<Mountpoint>,
    namespace: Option<Arc<MountNamespace>>,
    targets: Vec<UnmountTarget>,
}

impl UnmountPlan {
    /// Revalidates the attachments before expensive preparation.
    pub fn check_admission(&self) -> Result<(), UnmountCommitError> {
        let mut topology = TopologyUpdate::new(&self.domain);
        self.revalidate_for_flush_locked(&mut topology)
    }

    /// Returns the mountpoints included in this plan.
    pub fn targets(&self) -> impl Iterator<Item = &Arc<Mountpoint>> {
        self.targets.iter().map(|target| &target.mountpoint)
    }

    pub(super) fn is_normal(&self) -> bool {
        self.kind == UnmountKind::Normal
    }

    /// Returns whether any planned mountpoint currently has child mounts.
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

    fn revalidate_locked(&self) -> Result<(), UnmountCommitError> {
        if self.domain.topology_version() != self.topology_version {
            return Err(UnmountCommitError::TopologyChanged);
        }
        self.revalidate_targets_locked()
    }

    fn revalidate_targets_locked(&self) -> Result<(), UnmountCommitError> {
        if self.selected.mount_locks().contains(MountLocks::ATTACHMENT)
            || self
                .namespace
                .as_ref()
                .is_some_and(|namespace| !namespace.contains_mountpoint_locked(&self.selected))
        {
            return Err(UnmountCommitError::InvalidAttachment);
        }

        for target in &self.targets {
            let same_anchor = target
                .mountpoint
                .mount_anchor()
                .is_some_and(|anchor| Arc::ptr_eq(&anchor, &target.anchor));
            let same_slot = target
                .parent
                .children
                .lock()
                .get(target.anchor.key())
                .is_some_and(|mount| Arc::ptr_eq(mount, &target.mountpoint));
            if !same_anchor || !same_slot {
                return Err(UnmountCommitError::TopologyChanged);
            }
        }
        if self.kind == UnmountKind::Normal && (self.has_children() || self.has_active_uses()) {
            return Err(UnmountCommitError::ResourceBusy);
        }
        Ok(())
    }

    fn revalidate_for_flush_locked(
        &self,
        topology: &mut TopologyUpdate<'_>,
    ) -> Result<(), UnmountCommitError> {
        self.revalidate_targets_locked()?;
        if self.kind == UnmountKind::Normal
            && self.domain.topology_version() != self.topology_version
        {
            let source = &self.targets[0].mountpoint;
            let current = source
                .plan_unmount_locked(UnmountKind::Normal, topology)
                .map_err(|_| UnmountCommitError::TopologyChanged)?;
            // The new targets are borrowed from the topology here. Hold
            // their owners until the caller's topology transaction unlocks.
            for target in &current.targets {
                topology.keep_mount(&target.mountpoint);
            }
            if !current.has_same_targets(self) {
                return Err(UnmountCommitError::TopologyChanged);
            }
        }
        Ok(())
    }

    fn commit_locked(&self, topology: &mut TopologyUpdate<'_>) -> Result<(), UnmountCommitError> {
        self.revalidate_locked()?;
        self.detach_targets_locked(topology);
        Ok(())
    }

    fn commit_current_locked(
        &self,
        topology: &mut TopologyUpdate<'_>,
    ) -> Result<(), UnmountCommitError> {
        self.revalidate_targets_locked()?;
        self.detach_targets_locked(topology);
        Ok(())
    }

    fn detach_targets_locked(&self, topology: &mut TopologyUpdate<'_>) {
        for target in &self.targets {
            if target
                .mountpoint
                .mount_locks()
                .contains(MountLocks::ATTACHMENT)
            {
                let parent_retires = self
                    .targets
                    .iter()
                    .any(|other| Arc::ptr_eq(&other.mountpoint, &target.parent));
                if self.kind == UnmountKind::Detach && parent_retires {
                    continue;
                }
                // Only removal of the upstream peer may release this edge.
                if !parent_retires && !Arc::ptr_eq(&target.mountpoint, &self.selected) {
                    target
                        .mountpoint
                        .mount_locks
                        .lock()
                        .remove(MountLocks::ATTACHMENT);
                }
            }
            // Revalidation and removal use the same registered slot.
            target.parent.children.lock().remove(target.anchor.key());
            let retired = target.mountpoint.anchor.lock().take();
            topology.retire_anchor(retired);
            topology.changed_at(&target.parent);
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
    }

    /// Commits the removal after revalidating the plan against the topology.
    ///
    /// Returns [`UnmountCommitError::TopologyChanged`] if an attachment moved,
    /// or [`UnmountCommitError::ResourceBusy`] if a normal unmount gained a
    /// child mount or active use.
    pub fn commit(self) -> Result<(), UnmountCommitError> {
        let mut topology = TopologyUpdate::publication(&self.domain);
        self.commit_locked(&mut topology)
    }
}

impl Mountpoint {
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
            let mut topology = TopologyUpdate::publication(self.domain());
            plan.revalidate_for_flush_locked(&mut topology)?;
            plan.detach_targets_locked(&mut topology);
        }
        Ok(())
    }

    /// Plans a single unmount, including its propagation targets.
    ///
    /// Normal unmounts reject mounts with child mounts or active uses with
    /// [`VfsError::ResourceBusy`]. Detach plans include the whole descendant
    /// subtree in child-first order. A mount that is the domain root cannot be
    /// unmounted and returns [`VfsError::InvalidInput`].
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
        topology.pin_lineage(self);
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
        for mountpoint in &mounts {
            // Includes the whole lazy-detach or propagation set, before
            // any edge is removed or a normal unmount starts writing back.
            topology.keep_mount(mountpoint);
        }
        for mountpoint in mounts {
            let (parent, anchor) = mountpoint.binding().ok_or(VfsError::InvalidInput)?;
            topology.keep_mount(&parent);
            targets.push(UnmountTarget {
                mountpoint,
                parent,
                anchor,
            });
        }
        let plan = UnmountPlan {
            domain: self.domain().clone(),
            kind,
            namespace: None,
            selected: self.clone(),
            topology_version: self.domain().topology_version(),
            targets,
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

        let (source_parent, anchor) = mountpoint.binding().ok_or(VfsError::InvalidInput)?;
        let mut visited_parents = HashSet::new();
        let mut receiving_parents = Vec::new();
        Self::collect_receiving_parents(
            &source_parent,
            &mut visited_parents,
            &mut receiving_parents,
            topology,
        );
        if receiving_parents.is_empty() {
            return Ok(());
        }
        let source_path = Self::anchor_path(&source_parent, &anchor)?;
        let covered = anchor.location(source_parent);
        for parent in receiving_parents {
            if let Some(path) = parent.receiver_path(&covered, &source_path)
                && let Some(corresponding) = Self::corresponding_child(&parent, &path)?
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
            let mut topology = TopologyUpdate::publication(self.domain());
            plan = self.plan_unmount_locked(UnmountKind::Detach, &mut topology)?;
            plan.commit_current_locked(&mut topology)?;
        }
        Ok(())
    }
    pub fn detach_in(self: &Arc<Self>, namespace: &Arc<MountNamespace>) -> VfsResult<()> {
        let plan;
        {
            let mut topology = TopologyUpdate::publication(self.domain());
            if !namespace.contains_mountpoint_locked(self) {
                return Err(VfsError::InvalidInput);
            }
            plan = self.plan_unmount_locked(UnmountKind::Detach, &mut topology)?;
            plan.commit_current_locked(&mut topology)?;
        }
        Ok(())
    }
}
