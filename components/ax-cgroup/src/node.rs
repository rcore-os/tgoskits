use alloc::{
    collections::{BTreeMap, BTreeSet},
    string::{String, ToString},
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    any::Any,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use crate::{CgroupError, CgroupResult, ProcessId, pids::PidsState, sync::RawSpinLock};

static NEXT_CGROUP_ID: AtomicU64 = AtomicU64::new(2);
const NESTED_CHILDREN_LOCK_SUBCLASS: u32 = 1;
const NESTED_MEMBERS_LOCK_SUBCLASS: u32 = 1;
const PIDS_CONTROLLER: &[&str] = &["pids"];
const NO_CONTROLLERS: &[&str] = &[];

type Attachment = Arc<dyn Any + Send + Sync>;

/// A stable node in the cgroup v2 hierarchy.
pub struct CgroupNode {
    id: u64,
    name: String,
    parent: Option<Weak<Self>>,
    children: RawSpinLock<BTreeMap<String, Arc<Self>>>,
    members: RawSpinLock<NodeMembers>,
    pids: PidsState,
    pids_enabled_for_children: AtomicBool,
    attachment: RawSpinLock<Option<Attachment>>,
}

enum NodeMembers {
    Online(BTreeSet<ProcessId>),
    Offline {
        // Retain the historical ancestry after the tree releases this node.
        _parent_owner: Arc<CgroupNode>,
    },
}

impl CgroupNode {
    pub(crate) fn new_root() -> Arc<Self> {
        Arc::new(Self {
            id: 1,
            name: String::new(),
            parent: None,
            children: RawSpinLock::new(BTreeMap::new()),
            members: RawSpinLock::new(NodeMembers::Online(BTreeSet::new())),
            pids: PidsState::new(),
            pids_enabled_for_children: AtomicBool::new(false),
            attachment: RawSpinLock::new(None),
        })
    }

    /// Return the stable internal node ID.
    pub const fn id(&self) -> u64 {
        self.id
    }

    /// Return the local directory name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Upgrade and return the parent node.
    pub fn parent(&self) -> Option<Arc<Self>> {
        self.parent.as_ref().and_then(Weak::upgrade)
    }

    /// Return controllers this cgroup may enable for its direct children.
    pub fn available_controllers(&self) -> &'static [&'static str] {
        if self.parent.is_none()
            || self
                .parent()
                .is_some_and(|parent| parent.pids_enabled_for_children.load(Ordering::Acquire))
        {
            PIDS_CONTROLLER
        } else {
            NO_CONTROLLERS
        }
    }

    /// Return controllers enabled for direct child cgroups.
    pub fn enabled_subtree_controllers(&self) -> &'static [&'static str] {
        if self.pids_enabled_for_children.load(Ordering::Acquire) {
            PIDS_CONTROLLER
        } else {
            NO_CONTROLLERS
        }
    }

    /// Enable pids for direct children.
    ///
    /// The first controller increment intentionally supports only `+pids`.
    /// Other controller updates remain unsupported until their domain behavior
    /// is implemented and independently validated.
    pub fn write_subtree_control(&self, data: &str) -> CgroupResult<()> {
        if !self.is_online() {
            return Err(CgroupError::NotFound);
        }
        if data.trim() != "+pids" || !self.available_controllers().contains(&"pids") {
            return Err(CgroupError::InvalidInput);
        }
        self.pids_enabled_for_children
            .store(true, Ordering::Release);
        Ok(())
    }

    /// Return whether this non-root cgroup exposes pids interface files.
    pub fn has_pids_interface(&self) -> bool {
        self.parent.is_some() && self.available_controllers().contains(&"pids")
    }

    /// Render `pids.max`.
    pub fn pids_max_text(&self) -> CgroupResult<String> {
        self.require_pids_interface()?;
        Ok(self.pids.maximum_text())
    }

    /// Render `pids.current`.
    pub fn pids_current_text(&self) -> CgroupResult<String> {
        self.require_pids_interface()?;
        Ok(self.pids.current_text())
    }

    /// Render the lifetime high-water mark from `pids.peak`.
    pub fn pids_peak_text(&self) -> CgroupResult<String> {
        self.require_pids_interface()?;
        Ok(self.pids.peak_text())
    }

    /// Render `pids.events`.
    pub fn pids_events_text(&self) -> CgroupResult<String> {
        self.require_pids_interface()?;
        Ok(self.pids.events_text())
    }

    /// Update `pids.max`.
    pub fn write_pids_max(&self, data: &str) -> CgroupResult<()> {
        self.require_pids_interface()?;
        self.pids.set_maximum(data)
    }

    /// Returns the adaptation state shared by every view of this node.
    ///
    /// The OS adapter chooses one attachment type per node. Initializers run
    /// outside node locks and may run concurrently; only one result is retained.
    ///
    /// # Panics
    ///
    /// Panics if this node already has an attachment of a different type.
    pub fn attachment<T: Any + Send + Sync>(&self, initialize: impl FnOnce() -> Arc<T>) -> Arc<T> {
        if let Some(attachment) = self.attachment.lock_irqsave().clone() {
            return attachment
                .downcast()
                .expect("consistent cgroup attachment type");
        }
        let candidate = initialize();
        let attached = self
            .attachment
            .lock_irqsave()
            .get_or_insert_with(|| candidate.clone())
            .clone();
        attached
            .downcast()
            .expect("consistent cgroup attachment type")
    }

    /// Create a direct child.
    pub fn create_child(self: &Arc<Self>, name: &str) -> CgroupResult<Arc<Self>> {
        self.create_child_inner(name, None)
    }

    /// Create a direct child with its adaptation state installed before lookup.
    pub fn create_child_with_attachment<T: Any + Send + Sync>(
        self: &Arc<Self>,
        name: &str,
        attachment: Arc<T>,
    ) -> CgroupResult<Arc<Self>> {
        self.create_child_inner(name, Some(attachment))
    }

    fn create_child_inner(
        self: &Arc<Self>,
        name: &str,
        attachment: Option<Attachment>,
    ) -> CgroupResult<Arc<Self>> {
        if name.is_empty() || name == "." || name == ".." || name.contains('/') {
            return Err(CgroupError::InvalidInput);
        }

        let mut children = self.children.lock_irqsave();
        let members = self.members.lock_irqsave();
        if !matches!(&*members, NodeMembers::Online(_)) {
            return Err(CgroupError::NotFound);
        }
        if children.contains_key(name) {
            return Err(CgroupError::AlreadyExists);
        }
        let child = Arc::new(Self {
            id: NEXT_CGROUP_ID.fetch_add(1, Ordering::Relaxed),
            name: name.to_string(),
            parent: Some(Arc::downgrade(self)),
            children: RawSpinLock::new(BTreeMap::new()),
            members: RawSpinLock::new(NodeMembers::Online(BTreeSet::new())),
            pids: PidsState::new(),
            pids_enabled_for_children: AtomicBool::new(false),
            attachment: RawSpinLock::new(attachment),
        });
        children.insert(name.to_string(), Arc::clone(&child));
        Ok(child)
    }

    /// Look up a direct child.
    pub fn lookup_child(&self, name: &str) -> CgroupResult<Arc<Self>> {
        self.children
            .lock_irqsave()
            .get(name)
            .cloned()
            .ok_or(CgroupError::NotFound)
    }

    /// List direct child names.
    pub fn child_names(&self) -> Vec<String> {
        self.children.lock_irqsave().keys().cloned().collect()
    }

    /// Removes an empty child from the hierarchy while retaining old views.
    ///
    /// A namespace, mount, or descriptor owns the node's identity, not its
    /// admission state. Child creation and membership publication serialize
    /// with this transition before the parent link is released.
    pub fn remove_child(&self, name: &str) -> CgroupResult<()> {
        let mut children = self.children.lock_irqsave();
        let child = children.get(name).cloned().ok_or(CgroupError::NotFound)?;
        let grandchildren = child
            .children
            .lock_irqsave_nested(NESTED_CHILDREN_LOCK_SUBCLASS);
        if !grandchildren.is_empty() {
            return Err(CgroupError::ResourceBusy);
        }
        let mut members = child.members.lock_irqsave();
        match &*members {
            NodeMembers::Online(active) if active.is_empty() => {}
            NodeMembers::Online(_) => return Err(CgroupError::ResourceBusy),
            NodeMembers::Offline { .. } => return Err(CgroupError::NotFound),
        }
        let parent_owner = child.parent().expect("a linked cgroup retains its parent");
        let removed = children.remove(name);
        let retired_members = core::mem::replace(
            &mut *members,
            NodeMembers::Offline {
                _parent_owner: parent_owner,
            },
        );
        drop(members);
        drop(grandchildren);
        drop(children);
        // Final references can destroy OS adaptation state; do so outside locks.
        drop(retired_members);
        drop(removed);
        Ok(())
    }

    /// Returns whether this identity can still accept members or children.
    /// The result is a snapshot; mutating operations recheck under their locks.
    pub fn is_online(&self) -> bool {
        matches!(&*self.members.lock_irqsave(), NodeMembers::Online(_))
    }

    /// Returns a sorted snapshot of active process IDs.
    pub fn members(&self) -> Vec<ProcessId> {
        match &*self.members.lock_irqsave() {
            NodeMembers::Online(active) => active.iter().copied().collect(),
            NodeMembers::Offline { .. } => Vec::new(),
        }
    }

    pub(crate) fn add_member(&self, pid: ProcessId) -> CgroupResult<()> {
        let mut members = self.members.lock_irqsave();
        let NodeMembers::Online(active) = &mut *members else {
            return Err(CgroupError::NotFound);
        };
        if active.insert(pid) {
            Ok(())
        } else {
            Err(CgroupError::ResourceBusy)
        }
    }

    pub(crate) fn remove_member(&self, pid: ProcessId) -> bool {
        match &mut *self.members.lock_irqsave() {
            NodeMembers::Online(active) => active.remove(&pid),
            NodeMembers::Offline { .. } => false,
        }
    }

    pub(crate) fn has_member(&self, pid: ProcessId) -> bool {
        match &*self.members.lock_irqsave() {
            NodeMembers::Online(active) => active.contains(&pid),
            NodeMembers::Offline { .. } => false,
        }
    }

    pub(crate) fn move_member_to(&self, target: &Self, pid: ProcessId) -> CgroupResult<()> {
        if core::ptr::eq(self, target) {
            return self
                .has_member(pid)
                .then_some(())
                .ok_or(CgroupError::NoSuchProcess);
        }
        if self.id == target.id {
            return Err(CgroupError::InvalidInput);
        }
        let source_first = self.id < target.id;
        let (first, second) = if source_first {
            (self, target)
        } else {
            (target, self)
        };
        let mut first_members = first.members.lock_irqsave();
        let mut second_members = second
            .members
            .lock_irqsave_nested(NESTED_MEMBERS_LOCK_SUBCLASS);
        let (source, destination) = if source_first {
            (&mut *first_members, &mut *second_members)
        } else {
            (&mut *second_members, &mut *first_members)
        };
        let (NodeMembers::Online(source), NodeMembers::Online(destination)) = (source, destination)
        else {
            return Err(CgroupError::NotFound);
        };
        if !source.contains(&pid) {
            return Err(CgroupError::NoSuchProcess);
        }
        if destination.contains(&pid) {
            return Err(CgroupError::ResourceBusy);
        }
        source.remove(&pid);
        destination.insert(pid);
        Ok(())
    }

    pub(crate) fn try_charge_pids(&self) -> CgroupResult<()> {
        if !self.is_online() {
            return Err(CgroupError::NotFound);
        }
        self.pids.try_charge()
    }

    pub(crate) fn charge_pids_unchecked(&self, count: u64) {
        self.pids.charge_unchecked(count);
    }

    pub(crate) fn uncharge_pids(&self, count: u64) {
        self.pids.uncharge(count);
    }

    pub(crate) fn record_pids_max_event(&self) {
        self.pids.record_max_event();
    }

    fn require_pids_interface(&self) -> CgroupResult<()> {
        (self.is_online() && self.has_pids_interface())
            .then_some(())
            .ok_or(CgroupError::NotFound)
    }
}

fn ancestry(node: &Arc<CgroupNode>) -> Vec<Arc<CgroupNode>> {
    let mut nodes = Vec::new();
    let mut current = Some(Arc::clone(node));
    while let Some(node) = current {
        current = node.parent();
        nodes.push(node);
    }
    nodes
}

pub(crate) fn relative_path(root: &Arc<CgroupNode>, target: &Arc<CgroupNode>) -> String {
    if Arc::ptr_eq(root, target) {
        return "/".to_string();
    }

    let root_path = ancestry(root);
    let target_path = ancestry(target);
    let mut root_unique = root_path.len();
    let mut target_unique = target_path.len();
    while root_unique > 0
        && target_unique > 0
        && Arc::ptr_eq(&root_path[root_unique - 1], &target_path[target_unique - 1])
    {
        root_unique -= 1;
        target_unique -= 1;
    }

    let mut path = String::from("/");
    for index in 0..root_unique {
        if index != 0 {
            path.push('/');
        }
        path.push_str("..");
    }
    for node in target_path[..target_unique].iter().rev() {
        if path != "/" && !path.ends_with('/') {
            path.push('/');
        }
        path.push_str(node.name());
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_paths_relative_to_namespace_root() {
        let root = CgroupNode::new_root();
        let parent = root.create_child("parent").unwrap();
        let child = parent.create_child("child").unwrap();
        let sibling = root.create_child("sibling").unwrap();

        assert_eq!(relative_path(&parent, &parent), "/");
        assert_eq!(relative_path(&parent, &child), "/child");
        assert_eq!(relative_path(&child, &parent), "/..");
        assert_eq!(relative_path(&child, &sibling), "/../../sibling");
    }

    #[test]
    fn namespace_retains_removed_identity_without_preserving_admission() {
        let root = CgroupNode::new_root();
        let parent = root.create_child("parent").unwrap();
        let child = parent.create_child("child").unwrap();
        let namespace = crate::CgroupNamespace::new(child.clone());
        let retired = Arc::downgrade(&child);
        let old_id = child.id();
        parent.remove_child("child").unwrap();
        root.remove_child("parent").unwrap();
        drop(child);
        drop(parent);

        let historical = namespace.root();
        assert!(!historical.is_online());
        assert_eq!(relative_path(&historical, &root), "/../..");
        assert!(matches!(
            historical.create_child("late"),
            Err(CgroupError::NotFound)
        ));
        let replacement = root
            .create_child("parent")
            .unwrap()
            .create_child("child")
            .unwrap();
        assert_ne!(replacement.id(), old_id);
        assert!(replacement.is_online());
        drop(historical);
        drop(namespace);
        assert!(
            retired.upgrade().is_none(),
            "last owner releases the unlinked identity"
        );
    }

    #[test]
    fn exposes_pids_only_after_the_parent_enables_it() {
        let root = CgroupNode::new_root();
        let child = root.create_child("child").unwrap();

        assert_eq!(root.available_controllers(), ["pids"]);
        assert!(!child.has_pids_interface());
        assert_eq!(child.pids_max_text(), Err(CgroupError::NotFound));
        assert_eq!(child.pids_peak_text(), Err(CgroupError::NotFound));

        root.write_subtree_control("+pids").unwrap();

        assert!(child.has_pids_interface());
        assert_eq!(child.pids_max_text(), Ok(String::from("max\n")));
        assert_eq!(child.pids_peak_text(), Ok(String::from("0\n")));
    }

    #[test]
    fn directory_removal_rejects_children_without_changing_hierarchy() {
        let root = CgroupNode::new_root();
        let parent = root.create_child("parent").unwrap();
        let child = parent.create_child("child").unwrap();

        assert_eq!(root.remove_child("parent"), Err(CgroupError::ResourceBusy));
        assert!(Arc::ptr_eq(&root.lookup_child("parent").unwrap(), &parent));
        assert!(Arc::ptr_eq(&parent.lookup_child("child").unwrap(), &child));
        assert_eq!(parent.remove_child("child"), Ok(()));
        assert_eq!(root.remove_child("parent"), Ok(()));
    }
}
