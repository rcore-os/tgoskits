mod dir;
mod file;

use alloc::{
    borrow::ToOwned,
    boxed::Box,
    string::String,
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::{
    any::{Any, TypeId},
    fmt, iter, mem,
    ops::Deref,
};

use bitflags::bitflags;
pub use dir::*;
pub use file::*;
use inherit_methods_macro::inherit_methods;
use smallvec::SmallVec;

use crate::{
    FilesystemOps, InodeLock, Location, Metadata, MetadataUpdate, NamespaceAccess, NodeType,
    RawSpinLock, RawSpinLockGuard, VfsError, VfsResult, WritebackPolicy, namespace::BindingCheck,
    path::PathBuf,
};

bitflags! {
    #[derive(Debug, Clone, Copy)]
    pub struct NodeFlags: u32 {
        /// Indicates that this file behaves like a stream.
        ///
        /// Presence of this flag could inform the higher layers to omit
        /// maintaining a position for this file. `read_at` and `write_at` would
        /// be called with zero offset instead.
        const STREAM = 0x0001;

        /// Indicates that this file should not be cached.
        ///
        /// For instance, files in `/proc` or `/sys` may contain dynamic data
        /// that should not be cached.
        const NON_CACHEABLE = 0x0002;

        /// Indicates that this file should always be cached.
        ///
        /// For instance, files in tmpfs relies on page caching and do not have
        /// a backing device.
        const ALWAYS_CACHE = 0x0004;

        /// Indicates that operations on this file are always blocking.
        ///
        /// This could prevent higher layers from attempting to add unnecessary
        /// non-blocking handling.
        const BLOCKING = 0x0008;

        /// Indicates that every read or write transfers exactly one record.
        ///
        /// The direct backend then calls the node once per request instead
        /// of filling or draining the caller's buffer across records.
        const PACKET = 0x0010;
    }
}

/// Filesystem node operationss
#[allow(clippy::len_without_is_empty)]
pub trait NodeOps: Send + Sync + 'static {
    /// Gets the inode number of the node.
    fn inode(&self) -> u64;

    /// Gets the metadata of the node.
    fn metadata(&self) -> VfsResult<Metadata>;

    /// Updates the metadata of the node.
    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()>;

    /// Updates only `atime` for an implicit read without changing `ctime`.
    fn touch_atime(&self, atime: core::time::Duration) -> VfsResult<()> {
        self.update_metadata(MetadataUpdate {
            atime: Some(atime),
            ..Default::default()
        })
    }

    /// Gets the filesystem
    fn filesystem(&self) -> &dyn FilesystemOps;

    /// Gets the size of the node.
    fn len(&self) -> VfsResult<u64> {
        self.metadata().map(|m| m.size)
    }

    /// Synchronizes the file to disk.
    fn sync(&self, data_only: bool) -> VfsResult<()>;

    /// Casts the node to a `&dyn core::any::Any`.
    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync>;

    /// Returns the flags of the node.
    fn flags(&self) -> NodeFlags {
        NodeFlags::empty()
    }

    /// Queries inode-owned persistence flags. Mount policy is applied by the
    /// caller separately. Returns storage errors instead of hiding a failed
    /// inode read behind a buffered default.
    fn writeback_policy(&self) -> VfsResult<WritebackPolicy> {
        Ok(WritebackPolicy::empty())
    }

    /// Returns the optional persistent extended-attribute capability.
    fn xattr_ops(&self) -> Option<&dyn XattrOps> {
        None
    }

    /// Returns inode-owned state that survives eviction of directory entries.
    /// Memory filesystems use this for file contents shared by hard links.
    fn inode_user_data(&self) -> Option<&RawSpinLock<TypeMap>> {
        None
    }

    /// Returns `Ok(true)` when the backend's inner write path clears set-id
    /// privilege bits under its own inode lock so outer VFS wrappers skip
    /// performing a separate read-modify-write privilege clear on this node.
    fn clear_privs_override(&self) -> VfsResult<bool> {
        Ok(false)
    }

    /// Returns `true` when the backend's inner write path handles `mtime`
    /// updates under its own backing inode lock so outer VFS wrappers skip
    /// outer `touch_file_modified_time_locked` calls before/after mutation.
    fn write_timestamps_override(&self) -> bool {
        false
    }

    /// Returns a backend-managed inode lock shared across independent lookups
    /// of the same logical node (for example, overlayfs nodes whose backing
    /// identity can change across copy-up).
    fn shared_inode_lock(&self) -> Option<InodeLock> {
        None
    }

    /// Returns the underlying location that owns page-cache state for this
    /// node without mutating filesystem state (for example, an existing
    /// overlayfs upper file without triggering copy-up).
    fn cache_backing_location(&self) -> Option<Location> {
        None
    }
}

/// Persistent extended-attribute capability owned by a filesystem inode.
pub trait XattrOps: Send + Sync {
    fn get_xattr(&self, name: &[u8]) -> VfsResult<Vec<u8>>;

    fn list_xattrs(&self) -> VfsResult<Vec<Vec<u8>>>;

    fn set_xattr(&self, name: &[u8], value: &[u8], mode: XattrSetMode) -> VfsResult<()>;

    fn remove_xattr(&self, name: &[u8]) -> VfsResult<()>;
}

/// Create/replace policy passed through VFS without Linux flag bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XattrSetMode {
    Upsert,
    Create,
    Replace,
}

/// Reads the target stored by a symbolic-link inode.
pub trait SymlinkOps: NodeOps {
    fn read_link(&self) -> VfsResult<String>;

    /// Whether a successful ordinary `read_link` returns a target that cannot
    /// change for as long as this backing object lives.
    fn has_immutable_target(&self) -> bool {
        false
    }
}

/// Special inode kinds whose open semantics are assigned by the operating system.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpecialNodeKind {
    Fifo,
    Socket,
    CharacterDevice,
    BlockDevice,
}

impl TryFrom<NodeType> for SpecialNodeKind {
    type Error = VfsError;

    fn try_from(kind: NodeType) -> VfsResult<Self> {
        match kind {
            NodeType::Fifo => Ok(Self::Fifo),
            NodeType::Socket => Ok(Self::Socket),
            NodeType::CharacterDevice => Ok(Self::CharacterDevice),
            NodeType::BlockDevice => Ok(Self::BlockDevice),
            NodeType::RegularFile | NodeType::Directory | NodeType::Symlink | NodeType::Unknown => {
                Err(VfsError::InvalidInput)
            }
        }
    }
}

impl From<SpecialNodeKind> for NodeType {
    fn from(kind: SpecialNodeKind) -> Self {
        match kind {
            SpecialNodeKind::Fifo => Self::Fifo,
            SpecialNodeKind::Socket => Self::Socket,
            SpecialNodeKind::CharacterDevice => Self::CharacterDevice,
            SpecialNodeKind::BlockDevice => Self::BlockDevice,
        }
    }
}

enum NodeBody {
    Regular(FileNode),
    Special(Arc<dyn NodeOps>, SpecialNodeKind),
    Directory(Box<DirNode>),
    Symlink(Arc<dyn SymlinkOps>),
}

impl NodeBody {
    fn node_type(&self) -> NodeType {
        match self {
            Self::Regular(_) => NodeType::RegularFile,
            Self::Special(_, kind) => (*kind).into(),
            Self::Directory(_) => NodeType::Directory,
            Self::Symlink(_) => NodeType::Symlink,
        }
    }

    pub fn clone_inner(&self) -> Arc<dyn NodeOps> {
        match self {
            NodeBody::Regular(file) => file.inner().clone(),
            NodeBody::Special(node, _) => node.clone(),
            NodeBody::Directory(dir) => dir.inner().clone(),
            NodeBody::Symlink(link) => link.clone(),
        }
    }
}

impl Deref for NodeBody {
    type Target = dyn NodeOps;

    fn deref(&self) -> &Self::Target {
        match &self {
            NodeBody::Regular(file) => file.deref(),
            NodeBody::Special(node, _) => node.as_ref(),
            NodeBody::Directory(dir) => (**dir).deref(),
            NodeBody::Symlink(link) => link.as_ref(),
        }
    }
}

impl fmt::Debug for NodeBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NodeBody::Regular(file) => write!(f, "FileNode({})", file.inode()),
            NodeBody::Special(node, kind) => write!(f, "{kind:?}({})", node.inode()),
            NodeBody::Directory(dir) => write!(f, "DirNode({})", dir.inode()),
            NodeBody::Symlink(link) => write!(f, "Symlink({})", link.inode()),
        }
    }
}

/// Object identity, valid for comparisons while a strong or weak owner exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DentryId(usize);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum ReferenceKey {
    Root,
    Entry(DentryId),
}

#[derive(Debug)]
pub struct Reference {
    position: DentryPosition,
    transient_mount_slot: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SlotBinding {
    Unbound,
    Backing,
    MountShadow,
    DynamicBacking,
    Ephemeral,
}

impl Reference {
    pub fn new(parent: Option<DirEntry>, name: String) -> Self {
        let name = Arc::from(name);
        Self {
            transient_mount_slot: false,
            position: match parent {
                Some(parent) => DentryPosition::Linked { parent, name },
                None => DentryPosition::Anonymous { name },
            },
        }
    }

    pub(crate) fn transient_mount_slot(parent: DirEntry, name: String) -> Self {
        Self {
            transient_mount_slot: true,
            ..Self::new(Some(parent), name)
        }
    }

    fn slot_binding(&self) -> SlotBinding {
        let Some(dir) = self
            .position
            .parent()
            .and_then(|parent| parent.as_dir().ok())
        else {
            return SlotBinding::Unbound;
        };
        if self.transient_mount_slot {
            return SlotBinding::MountShadow;
        }
        match dir.inner().namespace_lookup_policy(self.position.name()) {
            NamespaceLookupPolicy::Permanent => SlotBinding::Backing,
            NamespaceLookupPolicy::Revalidate => SlotBinding::DynamicBacking,
            NamespaceLookupPolicy::Ephemeral => SlotBinding::Ephemeral,
        }
    }

    pub fn root() -> Self {
        Self {
            position: DentryPosition::Root,
            transient_mount_slot: false,
        }
    }
}

/// A consistent snapshot of a dentry's name and relation to its parent.
#[derive(Clone)]
pub enum DentryPosition {
    Root,
    Linked {
        parent: DirEntry,
        name: Arc<str>,
    },
    Disconnected {
        parent: DirEntry,
        name: Arc<str>,
    },
    /// The old spelling cannot authenticate new access after a native I/O failure.
    Indeterminate {
        parent: DirEntry,
        name: Arc<str>,
    },
    Anonymous {
        name: Arc<str>,
    },
}

impl DentryPosition {
    fn validate_binding(&self) -> VfsResult<()> {
        match self {
            Self::Root | Self::Linked { .. } => Ok(()),
            Self::Indeterminate { .. } => Err(VfsError::Io),
            Self::Disconnected { .. } | Self::Anonymous { .. } => Err(VfsError::NotFound),
        }
    }

    pub fn parent(&self) -> Option<&DirEntry> {
        match self {
            Self::Linked { parent, .. }
            | Self::Disconnected { parent, .. }
            | Self::Indeterminate { parent, .. } => Some(parent),
            Self::Root | Self::Anonymous { .. } => None,
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Linked { name, .. }
            | Self::Disconnected { name, .. }
            | Self::Indeterminate { name, .. }
            | Self::Anonymous { name } => name,
            Self::Root => "",
        }
    }
}

impl fmt::Debug for DentryPosition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self {
            Self::Root => "Root",
            Self::Linked { .. } => "Linked",
            Self::Disconnected { .. } => "Disconnected",
            Self::Indeterminate { .. } => "Indeterminate",
            Self::Anonymous { .. } => "Anonymous",
        };
        f.debug_struct(kind)
            .field("parent", &self.parent().map(DirEntry::id))
            .field("name", &self.name())
            .finish()
    }
}

#[derive(Default, Clone)]
pub struct TypeMap(SmallVec<[(TypeId, Arc<dyn Any + Send + Sync>); 2]>);
impl TypeMap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert<T: Any + Send + Sync>(&mut self, value: T) {
        self.0.push((TypeId::of::<T>(), Arc::new(value)));
    }

    pub fn get<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        self.0
            .iter()
            .find_map(|(id, value)| {
                if id == &TypeId::of::<T>() {
                    Some(value.clone())
                } else {
                    None
                }
            })
            .and_then(|value| value.downcast().ok())
    }

    pub fn get_or_insert_with<T: Any + Send + Sync>(&mut self, f: impl FnOnce() -> T) -> Arc<T> {
        if let Some(value) = self.get::<T>() {
            value
        } else {
            let value = f();
            self.insert(value);
            self.get::<T>().unwrap()
        }
    }
}

#[derive(Default)]
struct NameUse {
    users: usize,
    retiring: bool,
    attachments: usize,
    changing: bool,
}

// A covered name remains pinned until every copy of this anchor is retired.
pub(crate) struct MountNamePin(DirEntry);

impl fmt::Debug for MountNamePin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("MountNamePin").field(&self.0.id()).finish()
    }
}

impl Drop for MountNamePin {
    fn drop(&mut self) {
        self.0.0.name_use.lock().attachments -= 1;
    }
}

pub(crate) struct NameChange<'a>(&'a DirEntry);

impl Drop for NameChange<'_> {
    fn drop(&mut self) {
        let mut state = self.0.0.name_use.lock();
        state.changing = false;
        state.retiring = false;
    }
}

struct Inner {
    node: NodeBody,
    position: RawSpinLock<DentryPosition>,
    name_use: RawSpinLock<NameUse>,
    slot_binding: SlotBinding,
    user_data: RawSpinLock<TypeMap>,
}

impl fmt::Debug for Inner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Inner")
            .field("node", &self.node)
            .field("node_type", &self.node.node_type())
            .field("position", &self.position.lock().clone())
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct DirEntry(Arc<Inner>);

#[derive(Debug, Clone)]
pub struct WeakDirEntry(Weak<Inner>);

impl WeakDirEntry {
    fn is_alive(&self) -> bool {
        self.0.strong_count() != 0
    }

    /// Compares exact dentry identity without upgrading or running a destructor.
    pub fn points_to(&self, entry: &DirEntry) -> bool {
        core::ptr::eq(self.0.as_ptr(), Arc::as_ptr(&entry.0))
    }

    pub fn upgrade(&self) -> Option<DirEntry> {
        self.0.upgrade().map(DirEntry)
    }
}

#[inherit_methods(from = "self.0.node")]
impl DirEntry {
    pub fn inode(&self) -> u64;

    pub fn filesystem(&self) -> &dyn FilesystemOps;

    pub fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()>;

    pub fn touch_atime(&self, atime: core::time::Duration) -> VfsResult<()>;

    pub fn clear_privs_override(&self) -> VfsResult<bool>;

    pub fn write_timestamps_override(&self) -> bool;

    pub(crate) fn shared_inode_lock(&self) -> Option<InodeLock>;

    pub fn cache_backing_location(&self) -> Option<Location>;

    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> VfsResult<u64>;

    pub fn flags(&self) -> NodeFlags;

    pub fn writeback_policy(&self) -> VfsResult<WritebackPolicy>;

    pub fn sync(&self, data_only: bool) -> VfsResult<()>;
}

impl DirEntry {
    pub fn new_file(node: FileNode, reference: Reference) -> Self {
        Self::new_file_cyclic(|_| node, reference)
    }

    /// Creates a regular entry whose backend can retain that entry weakly.
    pub fn new_file_cyclic(
        node: impl FnOnce(WeakDirEntry) -> FileNode,
        reference: Reference,
    ) -> Self {
        Self::new_leaf_cyclic(|this| NodeBody::Regular(node(this)), reference)
    }

    /// Creates an inode with FIFO, socket, or device open semantics.
    pub fn new_special(
        node: Arc<dyn NodeOps>,
        kind: SpecialNodeKind,
        reference: Reference,
    ) -> Self {
        Self::new_special_cyclic(|_| node, kind, reference)
    }

    /// Creates a special entry whose backend can retain that entry weakly.
    pub fn new_special_cyclic(
        node: impl FnOnce(WeakDirEntry) -> Arc<dyn NodeOps>,
        kind: SpecialNodeKind,
        reference: Reference,
    ) -> Self {
        Self::new_leaf_cyclic(|this| NodeBody::Special(node(this), kind), reference)
    }

    // The weak entry cannot be upgraded until construction has returned.
    fn new_leaf_cyclic(node: impl FnOnce(WeakDirEntry) -> NodeBody, reference: Reference) -> Self {
        Self(Arc::new_cyclic(|this| Inner {
            node: node(WeakDirEntry(this.clone())),
            slot_binding: reference.slot_binding(),
            position: RawSpinLock::new(reference.position),
            name_use: RawSpinLock::default(),
            user_data: RawSpinLock::new(TypeMap::default()),
        }))
    }

    /// Creates a symbolic-link entry with its dedicated target capability.
    pub fn new_symlink(node: Arc<dyn SymlinkOps>, reference: Reference) -> Self {
        Self::new_symlink_cyclic(|_| node, reference)
    }

    /// Creates a symlink entry whose backend can retain that entry weakly.
    pub fn new_symlink_cyclic(
        node: impl FnOnce(WeakDirEntry) -> Arc<dyn SymlinkOps>,
        reference: Reference,
    ) -> Self {
        Self::new_leaf_cyclic(|this| NodeBody::Symlink(node(this)), reference)
    }

    pub fn new_dir(node_fn: impl FnOnce(WeakDirEntry) -> DirNode, reference: Reference) -> Self {
        Self(Arc::new_cyclic(|this| Inner {
            node: NodeBody::Directory(Box::new(
                node_fn(WeakDirEntry(this.clone())).with_entry(WeakDirEntry(this.clone())),
            )),
            slot_binding: reference.slot_binding(),
            position: RawSpinLock::new(reference.position),
            name_use: RawSpinLock::default(),
            user_data: RawSpinLock::new(TypeMap::default()),
        }))
    }

    pub fn metadata(&self) -> VfsResult<Metadata> {
        self.0.node.metadata().map(|mut metadata| {
            metadata.node_type = self.0.node.node_type();
            metadata
        })
    }

    pub fn downcast<T: NodeOps>(&self) -> VfsResult<Arc<T>> {
        self.0
            .node
            .clone_inner()
            .into_any()
            .downcast()
            .map_err(|_| VfsError::InvalidInput)
    }

    pub fn downgrade(&self) -> WeakDirEntry {
        WeakDirEntry(Arc::downgrade(&self.0))
    }

    pub(crate) fn key(&self) -> ReferenceKey {
        // Only a dentry created without a parent can be a filesystem root.
        // Moving a named entry never changes its mount key.
        if self.0.slot_binding == SlotBinding::Unbound
            && matches!(&*self.0.position.lock(), DentryPosition::Root)
        {
            ReferenceKey::Root
        } else {
            ReferenceKey::Entry(self.id())
        }
    }

    pub(crate) fn pin_mount_name(&self) -> VfsResult<MountNamePin> {
        if matches!(
            self.0.slot_binding,
            SlotBinding::Ephemeral | SlotBinding::Unbound
        ) {
            // Neither ephemeral nor anonymous entries have a stable mount slot.
            return Err(VfsError::OperationNotSupported);
        }
        let mut use_state = self.0.name_use.lock();
        if use_state.changing || !self.is_linked() {
            return Err(VfsError::ResourceBusy);
        }
        use_state.attachments += 1;
        Ok(MountNamePin(self.clone()))
    }

    /// Keep the covered identity reachable until the last attachment leaves.
    /// The next lookup then revalidates the underlying view.
    fn has_dynamic_cover(&self) -> bool {
        self.0.slot_binding == SlotBinding::DynamicBacking && self.0.name_use.lock().attachments > 0
    }

    fn is_mount_shadow(&self) -> bool {
        self.0.slot_binding == SlotBinding::MountShadow
    }

    // Called while the parent cache owns this shadow. Serialize retirement
    // with anchor capture, without acquiring the mount topology lock.
    fn try_retire_mount_shadow(&self) -> bool {
        debug_assert!(self.0.slot_binding == SlotBinding::MountShadow);
        let use_state = self.0.name_use.lock();
        if use_state.attachments != 0 {
            return false;
        }
        // A location held across eviction must not attach to a hidden slot.
        self.disconnect();
        true
    }

    pub(crate) fn acquire_user(&self) -> VfsResult<()> {
        let mut state = self.0.name_use.lock();
        if state.retiring {
            return Err(VfsError::ResourceBusy);
        }
        state.users += 1;
        Ok(())
    }

    pub(crate) fn release_user(&self) {
        self.0.name_use.lock().users -= 1;
    }

    /// Excludes new pins until the current name change finishes. Backends
    /// without orphan storage must call this before freeing an object's data.
    pub fn exclude_users_for_removal(&self) -> VfsResult<()> {
        let mut state = self.0.name_use.lock();
        if !state.changing {
            return Err(VfsError::BadState);
        }
        if state.users != 0 {
            return Err(VfsError::ResourceBusy);
        }
        state.retiring = true;
        Ok(())
    }

    pub(crate) fn begin_name_change(&self) -> VfsResult<Option<NameChange<'_>>> {
        if !matches!(
            self.0.slot_binding,
            SlotBinding::Backing | SlotBinding::DynamicBacking
        ) {
            return Ok(None);
        }
        let mut use_state = self.0.name_use.lock();
        if use_state.attachments != 0 || use_state.changing {
            return Err(VfsError::ResourceBusy);
        }
        use_state.changing = true;
        Ok(Some(NameChange(self)))
    }

    pub fn id(&self) -> DentryId {
        DentryId(self.as_ptr())
    }

    pub fn position(&self) -> DentryPosition {
        self.0.position.lock().clone()
    }

    /// Whether the snapshot is a root or a linked name.
    pub fn is_linked(&self) -> bool {
        matches!(
            &*self.0.position.lock(),
            DentryPosition::Root | DentryPosition::Linked { .. }
        )
    }

    pub(crate) fn validate_binding(&self) -> VfsResult<()> {
        self.0.position.lock().validate_binding()
    }

    // A mount-scoped proof must reach that mount's root, not just any
    // filesystem root. A bare directory has no mount and uses the latter.
    pub(crate) fn validate_binding_chain(
        &self,
        access: NamespaceAccess<'_>,
        mount_root: Option<&Self>,
    ) -> VfsResult<()> {
        self.check_binding_chain(BindingCheck::Guarded(access), mount_root)
    }

    pub(crate) fn check_binding_chain(
        &self,
        check: BindingCheck<'_>,
        mount_root: Option<&Self>,
    ) -> VfsResult<()> {
        let mut current = self.clone();
        let mut dynamic = Vec::new();
        loop {
            check.check_epoch()?;
            let position = current.0.position.lock();
            position.validate_binding()?;
            if mount_root.is_some_and(|root| current.ptr_eq(root)) {
                break;
            }
            let DentryPosition::Linked { parent, name } = &*position else {
                if mount_root.is_none() {
                    break;
                }
                return Err(VfsError::NotFound);
            };
            let parent = parent.clone();
            if matches!(
                current.0.slot_binding,
                SlotBinding::DynamicBacking | SlotBinding::Ephemeral
            ) {
                let BindingCheck::Guarded(access) = check else {
                    return Err(VfsError::WouldBlock);
                };
                let name = name.clone();
                drop(position);
                dynamic.push((access, parent.clone(), name, current));
            } else {
                drop(position);
            }
            current = parent;
        }
        // Check a dynamic edge only after its parent has proven reachability
        // from the mount root. Never search above a bind mount's root.
        for (access, parent, name, child) in dynamic.into_iter().rev() {
            parent
                .as_dir()?
                .validate_held_child_in(access, &name, &child)?;
        }
        Ok(())
    }

    pub(crate) fn is_linked_at(&self, parent: &Self, name: &str) -> bool {
        matches!(
            &*self.0.position.lock(),
            DentryPosition::Linked { parent: actual, name: component }
                if actual.ptr_eq(parent) && component.as_ref() == name
        )
    }

    fn relocate(&self, parent: DirEntry, name: Arc<str>) -> DentryPosition {
        mem::replace(
            &mut *self.0.position.lock(),
            DentryPosition::Linked { parent, name },
        )
    }

    fn disconnect(&self) {
        self.end_binding(false);
    }

    fn end_binding(&self, indeterminate: bool) {
        let mut position = self.0.position.lock();
        if let DentryPosition::Linked { parent, name } = &*position {
            let (parent, name) = (parent.clone(), name.clone());
            let next = if indeterminate {
                DentryPosition::Indeterminate { parent, name }
            } else {
                DentryPosition::Disconnected { parent, name }
            };
            let old = mem::replace(&mut *position, next);
            drop(position);
            drop(old);
        }
    }

    pub fn node_type(&self) -> NodeType {
        self.0.node.node_type()
    }

    pub fn parent(&self) -> Option<Self> {
        self.0.position.lock().parent().cloned()
    }

    pub fn name(&self) -> Arc<str> {
        match &*self.0.position.lock() {
            DentryPosition::Linked { name, .. }
            | DentryPosition::Disconnected { name, .. }
            | DentryPosition::Indeterminate { name, .. }
            | DentryPosition::Anonymous { name } => name.clone(),
            DentryPosition::Root => Arc::from(""),
        }
    }

    /// Checks if the entry is a root of a mount point.
    pub fn is_root_of_mount(&self) -> bool {
        self.0.position.lock().parent().is_none()
    }

    pub fn is_ancestor_of(&self, other: &Self) -> VfsResult<bool> {
        let mut current = other.clone();
        loop {
            if current.ptr_eq(self) {
                return Ok(true);
            }
            if let Some(parent) = current.parent() {
                current = parent;
            } else {
                break;
            }
        }
        Ok(false)
    }

    pub(crate) fn collect_absolute_path(&self, components: &mut Vec<String>) -> VfsResult<()> {
        let mut current = self.clone();
        loop {
            let position = current.position();
            if matches!(position, DentryPosition::Indeterminate { .. }) {
                return Err(VfsError::Io);
            }
            components.push(position.name().to_owned());
            if let Some(parent) = position.parent().cloned() {
                current = parent;
            } else {
                return Ok(());
            }
        }
    }

    pub fn absolute_path(&self) -> VfsResult<PathBuf> {
        let mut components = vec![];
        self.collect_absolute_path(&mut components)?;
        Ok(iter::once("/")
            .chain(components.iter().map(String::as_str).rev())
            .collect())
    }

    pub fn is_file(&self) -> bool {
        matches!(self.0.node, NodeBody::Regular(_) | NodeBody::Special(..))
    }

    pub fn is_dir(&self) -> bool {
        matches!(self.0.node, NodeBody::Directory(_))
    }

    pub fn as_file(&self) -> VfsResult<&FileNode> {
        match &self.0.node {
            NodeBody::Regular(file) => Ok(file),
            NodeBody::Directory(_) => Err(VfsError::IsADirectory),
            NodeBody::Special(..) | NodeBody::Symlink(_) => Err(VfsError::InvalidInput),
        }
    }

    /// Returns the special kind independently of backend metadata.
    pub fn special_kind(&self) -> Option<SpecialNodeKind> {
        match self.0.node {
            NodeBody::Special(_, kind) => Some(kind),
            _ => None,
        }
    }

    pub fn as_dir(&self) -> VfsResult<&DirNode> {
        match &self.0.node {
            NodeBody::Directory(dir) => Ok(dir),
            _ => Err(VfsError::NotADirectory),
        }
    }

    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub fn as_ptr(&self) -> usize {
        Arc::as_ptr(&self.0) as usize
    }

    /// Returns the target capability of a symbolic link.
    pub fn as_symlink(&self) -> VfsResult<&Arc<dyn SymlinkOps>> {
        match &self.0.node {
            NodeBody::Symlink(link) => Ok(link),
            _ => Err(VfsError::InvalidData),
        }
    }

    pub fn read_link(&self) -> VfsResult<String> {
        self.as_symlink()?.read_link()
    }

    pub fn user_data(&self) -> RawSpinLockGuard<'_, TypeMap> {
        match self.0.node.inode_user_data() {
            Some(state) => state.lock(),
            None => self.0.user_data.lock(),
        }
    }

    pub fn get_xattr(&self, name: &[u8]) -> VfsResult<Vec<u8>> {
        self.0
            .node
            .xattr_ops()
            .ok_or(VfsError::OperationNotSupported)?
            .get_xattr(name)
    }

    pub fn list_xattrs(&self) -> VfsResult<Vec<Vec<u8>>> {
        self.0
            .node
            .xattr_ops()
            .ok_or(VfsError::OperationNotSupported)?
            .list_xattrs()
    }

    pub fn set_xattr(&self, name: &[u8], value: &[u8], mode: XattrSetMode) -> VfsResult<()> {
        self.0
            .node
            .xattr_ops()
            .ok_or(VfsError::OperationNotSupported)?
            .set_xattr(name, value, mode)
    }

    pub fn remove_xattr(&self, name: &[u8]) -> VfsResult<()> {
        self.0
            .node
            .xattr_ops()
            .ok_or(VfsError::OperationNotSupported)?
            .remove_xattr(name)
    }
}
