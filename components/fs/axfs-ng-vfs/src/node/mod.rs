mod dir;
mod file;
mod times;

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
pub use times::{AccessTimeUpdate, BufferedFileTimes, PendingWriteTime};

use crate::{
    FilesystemOps, InodeIdentityToken, InodeLock, Metadata, MetadataUpdate, NamespaceAccess,
    NodeType, RawSpinLock, RawSpinLockGuard, VfsError, VfsResult, WritebackPolicy,
    namespace::BindingCheck, path::PathBuf,
};

bitflags! {
    /// Per-inode behavior flags consumed by VFS I/O layers.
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

        /// Indicates that one node read completes the caller's read request.
        ///
        /// This preserves device-defined read boundaries, such as PTY control
        /// notifications, without imposing record semantics on writes.
        const READ_ONCE = 0x0020;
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
    ///
    /// Fields set to `Some(_)` are applied according to the backend's native
    /// format capabilities; fields set to `None` must be preserved without
    /// implicitly synthesizing logical timestamps such as `ctime`. Callers are
    /// responsible for logical metadata policy (for example, stamping `ctime`
    /// on mode, owner, or explicit timestamp updates).
    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()>;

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
    ///
    /// Backends that allow hard links or non-`Permanent` directory lookup
    /// policies (`Revalidate` / `Ephemeral`), where independent lookups can
    /// produce distinct live [`DirEntry`] handles for the same inode, must
    /// expose shared inode state here so page caches and other VFS extensions
    /// stay attached to the inode.
    fn inode_user_data(&self) -> Option<&RawSpinLock<TypeMap>> {
        None
    }

    /// Returns an optional identity-retention token that keeps this node's
    /// `(FilesystemId, InodeId)` stable across dentry or object cache eviction
    /// and prevents premature inode-number reuse while held.
    ///
    /// Backends whose inode numbers already persist without slab-style reuse
    /// (such as on-disk ext4) return `None`; backends with reusable slab-backed
    /// inode tables (such as FAT and ramfs) return a token. Returned tokens must
    /// not hold open file handles, data storage, or strong filesystem/mount
    /// references that would block unlink retirement or unmount.
    fn retain_inode_identity(&self) -> Option<InodeIdentityToken> {
        None
    }

    /// Returns the inode-owned lock serializing logical metadata transactions
    /// on this node, or `None` when mutable metadata transactions are not
    /// supported (for example, read-only nodes such as SquashFS or synthetic
    /// mount stubs).
    ///
    /// Every backend that supports mutable metadata must store a stable
    /// [`InodeLock`] inside its canonical inode owner and return it here so
    /// independent lookups, hard links, revalidated entries, and copy-up
    /// transitions for the same inode always serialize on one lock.
    fn metadata_lock(&self) -> Option<&InodeLock> {
        None
    }
    /// Asynchronous counterpart of [`Self::metadata`].
    fn metadata_async(&self) -> crate::VfsFuture<'_, Metadata> {
        alloc::boxed::Box::pin(async move { self.metadata() })
    }

    /// Asynchronous counterpart of [`Self::len`].
    fn len_async(&self) -> crate::VfsFuture<'_, u64> {
        alloc::boxed::Box::pin(async move { self.len() })
    }

    /// Asynchronous counterpart of [`Self::update_metadata`].
    fn update_metadata_async(&self, update: MetadataUpdate) -> crate::VfsFuture<'_, ()> {
        alloc::boxed::Box::pin(async move { self.update_metadata(update) })
    }

    /// Asynchronous counterpart of [`Self::writeback_policy`].
    fn writeback_policy_async(&self) -> crate::VfsFuture<'_, WritebackPolicy> {
        alloc::boxed::Box::pin(async move { self.writeback_policy() })
    }

    /// Asynchronous counterpart of [`Self::sync`].
    fn sync_async(&self, data_only: bool) -> crate::VfsFuture<'_, ()> {
        alloc::boxed::Box::pin(async move { self.sync(data_only) })
    }
}

/// Persistent extended-attribute capability owned by a filesystem inode.
pub trait XattrOps: Send + Sync {
    /// Returns the value stored under `name`, or [`VfsError::DataMissing`] if absent.
    fn get_xattr(&self, name: &[u8]) -> VfsResult<Vec<u8>>;

    /// Returns the names of all extended attributes on this inode.
    fn list_xattrs(&self) -> VfsResult<Vec<Vec<u8>>>;

    /// Stores `value` under `name` according to `mode`.
    fn set_xattr(&self, name: &[u8], value: &[u8], mode: XattrSetMode) -> VfsResult<()>;

    /// Removes the extended attribute `name`, or returns [`VfsError::DataMissing`].
    fn remove_xattr(&self, name: &[u8]) -> VfsResult<()>;
}

/// Create/replace policy passed through VFS without Linux flag bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XattrSetMode {
    /// Create the attribute or replace its existing value.
    Upsert,
    /// Create the attribute and fail with [`VfsError::AlreadyExists`] if present.
    Create,
    /// Replace an existing attribute and fail with [`VfsError::DataMissing`] if absent.
    Replace,
}

/// Reads the target stored by a symbolic-link inode.
pub trait SymlinkOps: NodeOps {
    /// Returns the symbolic link's literal target string.
    fn read_link(&self) -> VfsResult<String>;

    /// Whether a successful ordinary `read_link` returns a target that cannot
    /// change for as long as this backing object lives.
    fn has_immutable_target(&self) -> bool {
        false
    }
    /// Asynchronous counterpart of [`Self::read_link`].
    fn read_link_async(&self) -> crate::VfsFuture<'_, String> {
        alloc::boxed::Box::pin(async move { self.read_link() })
    }
}

/// Special inode kinds whose open semantics are assigned by the operating system.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpecialNodeKind {
    /// A named pipe.
    Fifo,
    /// A socket endpoint.
    Socket,
    /// A character device.
    CharacterDevice,
    /// A block device.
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

/// Key identifying a mount root or a named directory entry within a mount tree.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum ReferenceKey {
    Root,
    Entry(DentryId),
}

/// Identity metadata linking a dentry to its parent and name.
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

// A namespace transition publishes the name and how to validate it together.
struct Binding {
    position: DentryPosition,
    slot: SlotBinding,
}

impl From<NamespaceLookupPolicy> for SlotBinding {
    fn from(policy: NamespaceLookupPolicy) -> Self {
        match policy {
            NamespaceLookupPolicy::Permanent => Self::Backing,
            NamespaceLookupPolicy::Revalidate => Self::DynamicBacking,
            NamespaceLookupPolicy::Ephemeral => Self::Ephemeral,
        }
    }
}

impl Reference {
    /// Creates a reference with an optional parent and entry name.
    ///
    /// Use [`Self::root`] to create a mount-root reference.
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
        dir.inner()
            .namespace_lookup_policy(self.position.name())
            .into()
    }

    fn into_binding(self) -> Binding {
        Binding {
            slot: self.slot_binding(),
            position: self.position,
        }
    }

    /// Creates the canonical reference for a mount root directory.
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
    /// A canonical mount-root position with no parent or entry name.
    Root,
    /// A live binding to a name in its parent directory.
    Linked {
        /// Parent directory entry that owns the binding.
        parent: DirEntry,
        /// Entry name within the parent directory.
        name: Arc<str>,
    },
    /// A binding known not to be live, retaining its former position for display only.
    Disconnected {
        /// Former parent directory retained for display and diagnostics.
        parent: DirEntry,
        /// Former component name retained for display and diagnostics.
        name: Arc<str>,
    },
    /// The old spelling cannot authenticate new access after a native I/O failure.
    Indeterminate {
        /// Parent directory remembered for diagnostics; it is not an access path.
        parent: DirEntry,
        /// Old component spelling whose current binding is unknown.
        name: Arc<str>,
    },
    /// A parentless entry with a local name but no directory binding.
    Anonymous {
        /// Local name used for display; it is not a resolvable directory entry.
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

    /// Returns the parent entry for linked, disconnected, and indeterminate
    /// positions.
    pub fn parent(&self) -> Option<&DirEntry> {
        match self {
            Self::Linked { parent, .. }
            | Self::Disconnected { parent, .. }
            | Self::Indeterminate { parent, .. } => Some(parent),
            Self::Root | Self::Anonymous { .. } => None,
        }
    }

    /// Returns this position's entry name; root positions use an empty string.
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

/// Type-erased per-inode storage keyed by Rust [`TypeId`].
#[derive(Default, Clone)]
pub struct TypeMap(SmallVec<[(TypeId, Arc<dyn Any + Send + Sync>); 2]>);
impl TypeMap {
    /// Creates an empty type map.
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends `value` to the map.
    ///
    /// Lookups return the first matching type, so inserting a type that is
    /// already present does not replace the existing value.
    pub fn insert<T: Any + Send + Sync>(&mut self, value: T) {
        self.0.push((TypeId::of::<T>(), Arc::new(value)));
    }

    /// Returns the first value stored for type `T`, if any.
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

    /// Returns the existing value for `T`, or creates and stores one with `f`.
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
    binding: RawSpinLock<Binding>,
    name_use: RawSpinLock<NameUse>,
    is_root: bool,
    user_data: RawSpinLock<TypeMap>,
}

impl fmt::Debug for Inner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Inner")
            .field("node", &self.node)
            .field("node_type", &self.node.node_type())
            .field("position", &self.binding.lock().position.clone())
            .finish()
    }
}

/// A shared directory entry handle combining a node with its dentry identity.
///
/// Clones refer to the same underlying node, metadata, and user data.
#[derive(Debug, Clone)]
pub struct DirEntry(Arc<Inner>);

/// Non-owning handle to a [`DirEntry`].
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

    /// Returns a strong entry handle while the underlying dentry is still alive.
    pub fn upgrade(&self) -> Option<DirEntry> {
        self.0.upgrade().map(DirEntry)
    }
}

#[inherit_methods(from = "self.0.node")]
impl DirEntry {
    /// Returns the inode number of this entry.
    pub fn inode(&self) -> u64;

    /// Returns the filesystem that owns this entry.
    pub fn filesystem(&self) -> &dyn FilesystemOps;

    pub(crate) fn metadata_lock(&self) -> Option<&InodeLock>;

    /// Returns the node's size in bytes.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> VfsResult<u64>;

    /// Returns the node's behavior flags.
    pub fn flags(&self) -> NodeFlags;

    /// Returns the inode's persistence writeback policy.
    pub fn writeback_policy(&self) -> VfsResult<WritebackPolicy>;

    /// Flushes node data, and metadata when `data_only` is false, to storage.
    pub fn sync(&self, data_only: bool) -> VfsResult<()>;
}

impl DirEntry {
    /// Low-level storage primitive that applies `update` directly to the
    /// backing [`NodeOps::update_metadata`] without checking mount read-only
    /// state or acquiring [`InodeLock`].
    ///
    /// Regular VFS callers must use [`crate::Location::update_metadata`],
    /// [`crate::Location::set_times_with`], or
    /// [`crate::Location::with_metadata_transaction`]. This primitive is
    /// intended only for initializing unpublished entries before mount
    /// publication and for backend-to-backend raw propagation where the outer
    /// backend already holds its metadata transaction.
    pub fn apply_metadata_raw(&self, update: MetadataUpdate) -> VfsResult<()> {
        self.0.node.update_metadata(update)
    }

    pub(crate) async fn apply_metadata_async(&self, update: MetadataUpdate) -> VfsResult<()> {
        self.0.node.update_metadata_async(update).await
    }

    /// Creates a regular-file dentry for `node` with the supplied reference.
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
            is_root: matches!(reference.position, DentryPosition::Root),
            binding: RawSpinLock::new_initialized(reference.into_binding()),
            name_use: RawSpinLock::default(),
            user_data: RawSpinLock::new_initialized(TypeMap::default()),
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

    /// Creates a directory dentry using `node_fn` and a weak self-reference.
    ///
    /// The callback may retain the weak entry to break parent/child cycles.
    pub fn new_dir(node_fn: impl FnOnce(WeakDirEntry) -> DirNode, reference: Reference) -> Self {
        Self(Arc::new_cyclic(|this| Inner {
            node: NodeBody::Directory(Box::new(
                node_fn(WeakDirEntry(this.clone())).with_entry(WeakDirEntry(this.clone())),
            )),
            is_root: matches!(reference.position, DentryPosition::Root),
            binding: RawSpinLock::new_initialized(reference.into_binding()),
            name_use: RawSpinLock::default(),
            user_data: RawSpinLock::new_initialized(TypeMap::default()),
        }))
    }

    /// Returns metadata for this entry with its type synchronized to the node body.
    pub fn metadata(&self) -> VfsResult<Metadata> {
        self.0.node.metadata().map(|mut metadata| {
            metadata.node_type = self.0.node.node_type();
            metadata
        })
    }

    /// Retrieves backend metadata, preserving the dentry's node type.
    pub async fn metadata_async(&self) -> VfsResult<Metadata> {
        let mut metadata = self.0.node.metadata_async().await?;
        metadata.node_type = self.0.node.node_type();
        Ok(metadata)
    }

    /// Synchronizes changes on this inode.
    pub async fn sync_async(&self, data_only: bool) -> VfsResult<()> {
        self.0.node.sync_async(data_only).await
    }

    /// Downcasts the underlying node operations to a concrete backend type.
    ///
    /// Returns [`VfsError::InvalidInput`] when the node is not an instance of `T`.
    pub fn downcast<T: NodeOps>(&self) -> VfsResult<Arc<T>> {
        self.0
            .node
            .clone_inner()
            .into_any()
            .downcast()
            .map_err(|_| VfsError::InvalidInput)
    }

    /// Creates a non-owning handle to this entry.
    pub fn downgrade(&self) -> WeakDirEntry {
        WeakDirEntry(Arc::downgrade(&self.0))
    }

    /// Returns the mount-tree identity key for this entry.
    pub(crate) fn key(&self) -> ReferenceKey {
        // Only a dentry created without a parent can be a filesystem root.
        // Moving a named entry never changes its mount key.
        if self.0.is_root {
            ReferenceKey::Root
        } else {
            ReferenceKey::Entry(self.id())
        }
    }

    pub(crate) fn pin_mount_name(&self) -> VfsResult<MountNamePin> {
        let mut use_state = self.0.name_use.lock();
        let binding = self.0.binding.lock();
        if matches!(binding.slot, SlotBinding::Ephemeral | SlotBinding::Unbound) {
            // Neither ephemeral nor anonymous entries have a stable mount slot.
            return Err(VfsError::OperationNotSupported);
        }
        if use_state.changing || !matches!(binding.position, DentryPosition::Linked { .. }) {
            return Err(VfsError::ResourceBusy);
        }
        use_state.attachments += 1;
        Ok(MountNamePin(self.clone()))
    }

    /// Keep the covered identity reachable until the last attachment leaves.
    /// The next lookup then revalidates the underlying view.
    fn has_dynamic_cover(&self) -> bool {
        let slot = self.0.binding.lock().slot;
        slot == SlotBinding::DynamicBacking && self.0.name_use.lock().attachments > 0
    }

    fn is_mount_shadow(&self) -> bool {
        self.0.binding.lock().slot == SlotBinding::MountShadow
    }

    // Called while the parent cache owns this shadow. Serialize retirement
    // with anchor capture, without acquiring the mount topology lock.
    fn try_retire_mount_shadow(&self) -> bool {
        debug_assert!(self.is_mount_shadow());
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
        let mut use_state = self.0.name_use.lock();
        if !matches!(
            self.0.binding.lock().slot,
            SlotBinding::Backing | SlotBinding::DynamicBacking
        ) {
            return Ok(None);
        }
        if use_state.attachments != 0 || use_state.changing {
            return Err(VfsError::ResourceBusy);
        }
        use_state.changing = true;
        Ok(Some(NameChange(self)))
    }

    /// Returns the stable identity of this dentry while it is alive.
    pub fn id(&self) -> DentryId {
        DentryId(self.as_ptr())
    }

    /// Returns a consistent snapshot of this dentry's namespace position.
    pub fn position(&self) -> DentryPosition {
        self.0.binding.lock().position.clone()
    }

    /// Whether the snapshot is a root or a linked name.
    pub fn is_linked(&self) -> bool {
        matches!(
            &self.0.binding.lock().position,
            DentryPosition::Root | DentryPosition::Linked { .. }
        )
    }

    pub(crate) fn validate_binding(&self) -> VfsResult<()> {
        self.0.binding.lock().position.validate_binding()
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
            let binding = current.0.binding.lock();
            binding.position.validate_binding()?;
            // Dynamic entries and cache-only mount shadows may disconnect
            // without a namespace write, even at the root of a bind mount.
            // Never let their ancestry become an epoch-only proof.
            if matches!(check, BindingCheck::Sampled(..))
                && !matches!(binding.slot, SlotBinding::Backing | SlotBinding::Unbound)
            {
                return Err(VfsError::WouldBlock);
            }
            if mount_root.is_some_and(|root| current.ptr_eq(root)) {
                break;
            }
            let DentryPosition::Linked { parent, name } = &binding.position else {
                if mount_root.is_none() {
                    break;
                }
                return Err(VfsError::NotFound);
            };
            let parent = parent.clone();
            if matches!(
                binding.slot,
                SlotBinding::DynamicBacking | SlotBinding::Ephemeral
            ) {
                let BindingCheck::Guarded(access) = check else {
                    return Err(VfsError::WouldBlock);
                };
                let name = name.clone();
                drop(binding);
                dynamic.push((access, parent.clone(), name, current));
            } else {
                drop(binding);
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
            &self.0.binding.lock().position,
            DentryPosition::Linked { parent: actual, name: component }
                if actual.ptr_eq(parent) && component.as_ref() == name
        )
    }

    fn relocate(
        &self,
        parent: DirEntry,
        name: Arc<str>,
        policy: NamespaceLookupPolicy,
    ) -> DentryPosition {
        let mut binding = self.0.binding.lock();
        binding.slot = policy.into();
        mem::replace(
            &mut binding.position,
            DentryPosition::Linked { parent, name },
        )
    }

    fn disconnect(&self) {
        self.end_binding(false);
    }

    fn end_binding(&self, indeterminate: bool) {
        let mut binding = self.0.binding.lock();
        if let DentryPosition::Linked { parent, name } = &binding.position {
            let (parent, name) = (parent.clone(), name.clone());
            let next = if indeterminate {
                DentryPosition::Indeterminate { parent, name }
            } else {
                DentryPosition::Disconnected { parent, name }
            };
            let old = mem::replace(&mut binding.position, next);
            drop(binding);
            drop(old);
        }
    }

    /// Returns the node type represented by this entry's node body.
    pub fn node_type(&self) -> NodeType {
        self.0.node.node_type()
    }

    /// Returns the parent directory entry, or `None` if this entry has no parent.
    pub fn parent(&self) -> Option<Self> {
        self.0.binding.lock().position.parent().cloned()
    }

    /// Returns this entry's name; mount roots use an empty string.
    pub fn name(&self) -> Arc<str> {
        match &self.0.binding.lock().position {
            DentryPosition::Linked { name, .. }
            | DentryPosition::Disconnected { name, .. }
            | DentryPosition::Indeterminate { name, .. }
            | DentryPosition::Anonymous { name } => name.clone(),
            DentryPosition::Root => Arc::from(""),
        }
    }

    /// Checks if the entry is a root of a mount point.
    pub fn is_root_of_mount(&self) -> bool {
        self.0.binding.lock().position.parent().is_none()
    }

    /// Returns whether `self` is `other` or one of its directory ancestors.
    ///
    /// The walk follows stored parent references within the filesystem tree.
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

    /// Builds the absolute path of this entry from its parent chain.
    ///
    /// Path construction stops at a reference without a parent and roots the
    /// result at `/`; mountpoints are not traversed by this method.
    pub fn absolute_path(&self) -> VfsResult<PathBuf> {
        let mut components = vec![];
        self.collect_absolute_path(&mut components)?;
        Ok(iter::once("/")
            .chain(components.iter().map(String::as_str).rev())
            .collect())
    }

    /// Returns whether this entry is a regular file or a special file.
    ///
    /// Directories and symbolic links return `false`.
    pub fn is_file(&self) -> bool {
        matches!(self.0.node, NodeBody::Regular(_) | NodeBody::Special(..))
    }

    /// Returns whether this entry is a directory.
    pub fn is_dir(&self) -> bool {
        matches!(self.0.node, NodeBody::Directory(_))
    }

    /// Returns the regular-file node, or an error for other node types.
    ///
    /// Returns [`VfsError::IsADirectory`] for directories and
    /// [`VfsError::InvalidInput`] for special files and symbolic links.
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

    /// Returns the directory node, or [`VfsError::NotADirectory`] for other types.
    pub fn as_dir(&self) -> VfsResult<&DirNode> {
        match &self.0.node {
            NodeBody::Directory(dir) => Ok(dir),
            _ => Err(VfsError::NotADirectory),
        }
    }

    /// Returns whether both handles point to the same underlying dentry.
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Returns the underlying dentry address for identity hashing and diagnostics.
    ///
    /// The returned address must not be dereferenced.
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

    /// Reads the symbolic link target, or returns [`VfsError::InvalidData`] if
    /// this entry is not a symbolic link.
    pub fn read_link(&self) -> VfsResult<String> {
        self.as_symlink()?.read_link()
    }

    /// Locks state owned by this directory entry, even for shared inodes.
    /// A lease that retains the inode must not be stored on the inode itself.
    pub fn dentry_data(&self) -> RawSpinLockGuard<'_, TypeMap> {
        self.0.user_data.lock()
    }

    /// Locks and returns inode-owned state, falling back to dentry-local state.
    pub fn user_data(&self) -> RawSpinLockGuard<'_, TypeMap> {
        match self.0.node.inode_user_data() {
            Some(state) => state.lock(),
            None => self.0.user_data.lock(),
        }
    }

    /// Returns an optional token retaining this node's `(FilesystemId, InodeId)`
    /// across dentry cache eviction and re-lookup while linked.
    pub fn retain_inode_identity(&self) -> Option<InodeIdentityToken> {
        self.0.node.retain_inode_identity()
    }

    /// Returns the extended attribute `name`, or [`VfsError::OperationNotSupported`]
    /// when the inode does not support extended attributes.
    pub fn get_xattr(&self, name: &[u8]) -> VfsResult<Vec<u8>> {
        self.0
            .node
            .xattr_ops()
            .ok_or(VfsError::OperationNotSupported)?
            .get_xattr(name)
    }

    /// Lists extended-attribute names, or returns
    /// [`VfsError::OperationNotSupported`] when unsupported.
    pub fn list_xattrs(&self) -> VfsResult<Vec<Vec<u8>>> {
        self.0
            .node
            .xattr_ops()
            .ok_or(VfsError::OperationNotSupported)?
            .list_xattrs()
    }

    /// Sets extended attribute `name` according to `mode`, or returns
    /// [`VfsError::OperationNotSupported`] when unsupported.
    pub fn set_xattr(&self, name: &[u8], value: &[u8], mode: XattrSetMode) -> VfsResult<()> {
        self.0
            .node
            .xattr_ops()
            .ok_or(VfsError::OperationNotSupported)?
            .set_xattr(name, value, mode)
    }

    /// Removes extended attribute `name`, or returns
    /// [`VfsError::OperationNotSupported`] when unsupported.
    pub fn remove_xattr(&self, name: &[u8]) -> VfsResult<()> {
        self.0
            .node
            .xattr_ops()
            .ok_or(VfsError::OperationNotSupported)?
            .remove_xattr(name)
    }
}
