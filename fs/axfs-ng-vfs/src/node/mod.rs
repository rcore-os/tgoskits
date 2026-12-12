mod dir;
mod file;

use alloc::{
    borrow::ToOwned,
    string::String,
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::{
    any::{Any, TypeId},
    fmt, iter,
    ops::Deref,
};

use bitflags::bitflags;
pub use dir::*;
pub use file::*;
use inherit_methods_macro::inherit_methods;
use smallvec::SmallVec;

use crate::{
    FilesystemOps, InodeLock, Location, Metadata, MetadataUpdate, NodeType, RawSpinLock,
    RawSpinLockGuard, VfsError, VfsResult, WritebackPolicy, path::PathBuf,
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
    Directory(DirNode),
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
            NodeBody::Directory(dir) => dir.deref(),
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

pub type ReferenceKey = (usize, String);

#[derive(Debug)]
pub struct Reference {
    parent: Option<DirEntry>,
    name: String,
}

impl Reference {
    pub fn new(parent: Option<DirEntry>, name: String) -> Self {
        Self { parent, name }
    }

    pub fn root() -> Self {
        Self::new(None, String::new())
    }

    pub fn key(&self) -> ReferenceKey {
        let address = self
            .parent
            .as_ref()
            .map_or(0, |it| Arc::as_ptr(&it.0) as usize);
        (address, self.name.clone())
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

struct Inner {
    node: NodeBody,
    reference: Reference,
    user_data: RawSpinLock<TypeMap>,
}

impl fmt::Debug for Inner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Inner")
            .field("node", &self.node)
            .field("node_type", &self.node.node_type())
            .field("reference", &self.reference)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct DirEntry(Arc<Inner>);

#[derive(Debug, Clone)]
pub struct WeakDirEntry(Weak<Inner>);

impl WeakDirEntry {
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
        Self::new_leaf(NodeBody::Regular(node), reference)
    }

    /// Creates an inode with FIFO, socket, or device open semantics.
    pub fn new_special(
        node: Arc<dyn NodeOps>,
        kind: SpecialNodeKind,
        reference: Reference,
    ) -> Self {
        Self::new_leaf(NodeBody::Special(node, kind), reference)
    }

    fn new_leaf(node: NodeBody, reference: Reference) -> Self {
        Self(Arc::new(Inner {
            node,
            reference,
            user_data: RawSpinLock::new(TypeMap::default()),
        }))
    }

    /// Creates a symbolic-link entry with its dedicated target capability.
    pub fn new_symlink(node: Arc<dyn SymlinkOps>, reference: Reference) -> Self {
        Self::new_leaf(NodeBody::Symlink(node), reference)
    }

    pub fn new_dir(node_fn: impl FnOnce(WeakDirEntry) -> DirNode, reference: Reference) -> Self {
        Self(Arc::new_cyclic(|this| Inner {
            node: NodeBody::Directory(node_fn(WeakDirEntry(this.clone()))),
            reference,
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

    pub fn key(&self) -> ReferenceKey {
        self.0.reference.key()
    }

    pub fn node_type(&self) -> NodeType {
        self.0.node.node_type()
    }

    pub fn parent(&self) -> Option<Self> {
        self.0.reference.parent.clone()
    }

    pub fn name(&self) -> &str {
        &self.0.reference.name
    }

    /// Checks if the entry is a root of a mount point.
    pub fn is_root_of_mount(&self) -> bool {
        self.0.reference.parent.is_none()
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

    pub(crate) fn collect_absolute_path(&self, components: &mut Vec<String>) {
        let mut current = self.clone();
        loop {
            components.push(current.name().to_owned());
            if let Some(parent) = current.parent() {
                current = parent;
            } else {
                break;
            }
        }
    }

    pub fn absolute_path(&self) -> VfsResult<PathBuf> {
        let mut components = vec![];
        self.collect_absolute_path(&mut components);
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
