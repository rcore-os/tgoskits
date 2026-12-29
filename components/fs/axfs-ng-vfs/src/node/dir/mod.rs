//! Directory operations, namespace mutations, and cached name resolution.

use alloc::{boxed::Box, sync::Arc};
use core::{any::Any, ops::Deref};

use super::{DirEntry, FileExtentMap, FileExtentTarget};
use crate::{
    DeviceId, Mountpoint, NodeOps, NodePermission, NodeType, RawSpinLock, VfsError, VfsResult,
    WeakDirEntry,
    path::{DOT, DOTDOT, ValidatedName},
};

mod cache;
mod pending;
mod transaction;
use cache::DirectoryCache;
pub use transaction::{
    CanonicalSlot, InstallEffect, NameKey, NamespaceDirMutOps, NamespaceLookupPolicy,
    NamespaceOutcome, RemoveEffect, RenameEffect, SlotAfter,
};

/// A trait for a sink that can receive directory entries.
pub trait DirEntrySink {
    /// Accept a directory entry, returns `false` if the sink is full.
    ///
    /// `cursor` identifies the next entry to be read. Its continuation is
    /// backend-private and must be preserved by an open directory handle.
    ///
    /// It's not recommended to operate on the node inside the `accept`
    /// function, since some filesystem may impose a lock while iterating the
    /// directory, and operating on the node may cause deadlock.
    fn accept(
        &mut self,
        name: &[u8],
        ino: u64,
        node_type: NodeType,
        cursor: DirectoryCursor,
    ) -> bool;
}

impl<F: FnMut(&[u8], u64, NodeType, DirectoryCursor) -> bool> DirEntrySink for F {
    fn accept(
        &mut self,
        name: &[u8],
        ino: u64,
        node_type: NodeType,
        cursor: DirectoryCursor,
    ) -> bool {
        self(name, ino, node_type, cursor)
    }
}

/// Directory position shared between a filesystem and one open-directory
/// description.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DirectoryCursor {
    offset: u64,
    continuation: u64,
    observed_change_attribute: Option<u64>,
}

impl DirectoryCursor {
    /// Cursor positioned at the beginning of a directory.
    pub const START: Self = Self::new(0);

    /// Creates a cursor with a visible `offset` and no continuation state.
    pub const fn new(offset: u64) -> Self {
        Self {
            offset,
            continuation: 0,
            observed_change_attribute: None,
        }
    }

    /// Creates a cursor with a visible offset and backend-private continuation.
    pub const fn with_continuation(offset: u64, continuation: u64) -> Self {
        Self {
            offset,
            continuation,
            observed_change_attribute: None,
        }
    }

    /// Associates filesystem-private continuation state with the directory
    /// change attribute against which it was produced.
    pub const fn with_observed_change_attribute(
        offset: u64,
        continuation: u64,
        change_attribute: u64,
    ) -> Self {
        Self {
            offset,
            continuation,
            observed_change_attribute: Some(change_attribute),
        }
    }

    /// Returns the visible directory position reported to callers.
    pub const fn offset(self) -> u64 {
        self.offset
    }

    /// Returns the opaque backend continuation value.
    pub const fn continuation(self) -> u64 {
        self.continuation
    }

    /// Returns the directory change attribute observed with this cursor, if any.
    pub const fn observed_change_attribute(self) -> Option<u64> {
        self.observed_change_attribute
    }
}

/// Opaque filesystem-private cache owned by one open directory description.
///
/// The explicit [`DirectoryCursor`] remains the authoritative position, so a
/// filesystem may populate or discard this state before an operation commits
/// its visible cursor.
pub trait DirectoryReadState: Send {
    /// Returns this state as [`Any`] so a backend can recover concrete state.
    fn as_any_mut(&mut self) -> &mut dyn Any;
}

impl<T: Any + Send> DirectoryReadState for T {
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// Typed filesystem rename behavior independent from Linux numeric flags.
///
/// Only valid `renameat2` combinations are constructible. `NOREPLACE` can be
/// combined with `WHITEOUT`, while `EXCHANGE` excludes both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenameOptions {
    no_replace: bool,
    exchange: bool,
    whiteout: bool,
}

impl RenameOptions {
    /// Replace an existing destination entry.
    pub const REPLACE: Self = Self::new(false, false, false);
    /// Fail with [`VfsError::AlreadyExists`] if the destination exists.
    pub const NO_REPLACE: Self = Self::new(true, false, false);
    /// Atomically exchange the source and destination entries.
    pub const EXCHANGE: Self = Self::new(false, true, false);
    /// Replace the source with a whiteout marker after moving it.
    pub const WHITEOUT: Self = Self::new(false, false, true);
    /// Create a whiteout at the source and fail if the destination exists.
    pub const WHITEOUT_NO_REPLACE: Self = Self::new(true, false, true);

    const fn new(no_replace: bool, exchange: bool, whiteout: bool) -> Self {
        Self {
            no_replace,
            exchange,
            whiteout,
        }
    }

    /// Returns whether an existing destination must fail the rename.
    pub const fn no_replace(self) -> bool {
        self.no_replace
    }

    /// Returns whether source and destination should be exchanged atomically.
    pub const fn exchange(self) -> bool {
        self.exchange
    }

    /// Returns whether a whiteout marker should be created at the source name.
    pub const fn whiteout(self) -> bool {
        self.whiteout
    }
}

impl Default for RenameOptions {
    fn default() -> Self {
        Self::REPLACE
    }
}

/// Parameters that must be supplied when the directory entry is created.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CreateSpec<'a> {
    /// Create an empty regular file.
    Regular,
    /// Create an empty directory.
    Directory,
    /// Create a symbolic link pointing to `target`.
    Symlink {
        /// Literal symbolic-link target.
        target: &'a str,
    },
    /// Create a named pipe.
    Fifo,
    /// Create a socket inode.
    Socket,
    /// Create a character device.
    CharacterDevice(
        /// Device number assigned to the new character device.
        DeviceId,
    ),
    /// Create a block device.
    BlockDevice(
        /// Device number assigned to the new block device.
        DeviceId,
    ),
}

impl CreateSpec<'_> {
    /// Returns the [`NodeType`] represented by this creation specification.
    pub const fn node_type(self) -> NodeType {
        match self {
            Self::Regular => NodeType::RegularFile,
            Self::Directory => NodeType::Directory,
            Self::Symlink { .. } => NodeType::Symlink,
            Self::Fifo => NodeType::Fifo,
            Self::Socket => NodeType::Socket,
            Self::CharacterDevice(_) => NodeType::CharacterDevice,
            Self::BlockDevice(_) => NodeType::BlockDevice,
        }
    }

    /// Returns the device identifier for device-node specifications.
    pub const fn device(self) -> Option<DeviceId> {
        match self {
            Self::CharacterDevice(device) | Self::BlockDevice(device) => Some(device),
            _ => None,
        }
    }
}

/// Initial DAC attributes associated with a new inode.
#[derive(Clone, Copy, Debug)]
pub struct CreateAttr {
    /// Initial permission mode of the new inode.
    pub permission: NodePermission,
    /// Owner user ID.
    pub uid: u32,
    /// Owner group ID.
    pub gid: u32,
}

impl CreateAttr {
    /// Creates initial ownership and permission attributes for a new inode.
    pub const fn new(permission: NodePermission, uid: u32, gid: u32) -> Self {
        Self {
            permission,
            uid,
            gid,
        }
    }
}

/// Resolves folded names and aliases under namespace access. A missing
/// name must map to the key that a successful creation would install.
pub trait NativeNameResolver {
    /// Maps `name` to the canonical namespace key for `access`.
    fn name_key(
        &self,
        access: crate::NamespaceAccess<'_>,
        name: ValidatedName<'_>,
    ) -> VfsResult<NameKey>;
}

/// Filesystem operations for a directory node.
pub trait DirNodeOps: NodeOps {
    /// Queries allocated mappings for a filesystem-backed directory inode.
    fn map_extents(
        &self,
        _offset: u64,
        _len: u64,
        _target: FileExtentTarget,
        _extent_limit: usize,
    ) -> VfsResult<FileExtentMap> {
        Err(VfsError::OperationNotSupported)
    }

    /// Reads directory entries.
    ///
    /// Returns the number of entries read.
    ///
    /// Implementations should ensure that `.` and `..` are present in the
    /// result.
    fn read_dir(&self, cursor: DirectoryCursor, sink: &mut dyn DirEntrySink) -> VfsResult<usize>;

    /// Creates private state for one open directory description.
    fn open_directory_read_state(&self) -> VfsResult<Box<dyn DirectoryReadState>> {
        Ok(Box::new(()))
    }

    /// Reads directory entries while retaining state owned by one open handle.
    fn read_dir_with_state(
        &self,
        _state: &mut dyn DirectoryReadState,
        cursor: DirectoryCursor,
        sink: &mut dyn DirEntrySink,
    ) -> VfsResult<usize> {
        self.read_dir(cursor, sink)
    }

    /// Returns the visible cursor used as the origin of `SEEK_END`.
    ///
    /// The default is the directory byte size. Filesystems whose directory
    /// positions are not byte offsets must expose their own terminal cookie.
    fn directory_end_cursor(&self) -> VfsResult<DirectoryCursor> {
        self.len().map(DirectoryCursor::new)
    }

    /// Determines identity reuse for this canonical name in a transaction.
    /// The policy must not change over the lifetime of the view.
    fn namespace_lookup_policy(&self, name: &str) -> NamespaceLookupPolicy {
        if self.is_cacheable_child(name) {
            NamespaceLookupPolicy::Permanent
        } else {
            NamespaceLookupPolicy::Ephemeral
        }
    }

    /// Revalidates this exact dentry against its native slot in this view.
    ///
    /// `Revalidate` implementations compare the native owner, not inode
    /// numbers. `Ephemeral` can opt into held origin checks with the same
    /// proof, without gaining any cached identity. `Ok(false)` proves absence
    /// or replacement; an error does not.
    /// Do not reopen the namespace or invoke pathname convenience methods.
    fn revalidate_child_in(
        &self,
        _access: crate::NamespaceAccess<'_>,
        _key: &NameKey,
        _expected: &DirEntry,
    ) -> VfsResult<bool> {
        Err(VfsError::OperationNotSupported)
    }

    /// Prepares a backend owner for this name before any namespace guard is
    /// acquired. It must not change pathname bindings or certify the result
    /// of a later lookup. Backends requiring no preparation leave this a no-op.
    fn prepare_namespace_lookup(&self, _name: ValidatedName<'_>) -> VfsResult<()> {
        Ok(())
    }

    /// Native spelling rules are part of lookup, even on a resident hit.
    /// Exact-name directories use the default and need no native query.
    fn name_resolver(&self) -> Option<&dyn NativeNameResolver> {
        None
    }

    /// Loads the object in a canonical slot, without taking a namespace guard.
    /// Layered directories must propagate `access` to their backing layers.
    fn lookup_in(&self, access: crate::NamespaceAccess<'_>, key: &NameKey) -> VfsResult<DirEntry>;

    /// Supplies effect-reporting native operations for a transactional directory.
    fn namespace_mut_ops(&self) -> VfsResult<&dyn NamespaceDirMutOps> {
        Err(VfsError::OperationNotSupported)
    }

    /// Returns whether directory entries can be cached.
    ///
    /// Some filesystems (like '/proc') may not support caching directory
    /// entries, as they may change frequently or not be backed by persistent
    /// storage.
    ///
    /// If this returns `false`, the directory will not be cached in dentry and
    /// each call to [`DirNode::lookup`] will end up calling [`Self::lookup_in`].
    /// Implementations should take care to handle cases where [`Self::lookup_in`] is
    /// called multiple times for the same name.
    fn is_cacheable(&self) -> bool {
        true
    }

    /// Returns whether a child may be cached. Mixed directories can keep
    /// stable mount points cached while resolving changing entries on demand.
    fn is_cacheable_child(&self, _name: &str) -> bool {
        self.is_cacheable()
    }
    /// Whether this immutable directory can never contain ordinary entries.
    fn is_permanently_empty(&self) -> bool {
        false
    }

    /// Checks whether the directory currently has children.
    fn has_children(&self) -> VfsResult<bool> {
        let mut has_children = false;
        self.read_dir(DirectoryCursor::START, &mut |name: &[u8], _, _, _| {
            if name != DOT.as_bytes() && name != DOTDOT.as_bytes() {
                has_children = true;
                false
            } else {
                true
            }
        })?;
        Ok(has_children)
    }

    /// Checks whether this held directory has children under the caller's
    /// namespace guard. Layered implementations must propagate `access`.
    fn has_children_in(&self, _access: crate::NamespaceAccess<'_>) -> VfsResult<bool> {
        self.has_children()
    }
    /// Asynchronous counterpart of [`Self::read_dir`].
    fn read_dir_async<'a>(
        &'a self,
        cursor: DirectoryCursor,
        sink: &'a mut dyn DirEntrySink,
    ) -> crate::VfsFuture<'a, usize> {
        alloc::boxed::Box::pin(async move { self.read_dir(cursor, sink) })
    }

    /// Opt into asynchronous slot selection for permanent directory identities.
    /// Implement all supported mutations on the same asynchronous backend.
    fn supports_async_namespace(&self) -> bool {
        false
    }

    /// Load one canonical child outside the namespace gate.
    fn lookup_async<'a>(&'a self, _key: &'a NameKey) -> crate::VfsFuture<'a, DirEntry> {
        Box::pin(async { Err(VfsError::OperationNotSupported) })
    }
}
/// Inodes that may be created by an open operation.
#[derive(Clone, Copy, Debug, Default)]
pub enum OpenCreateKind {
    #[default]
    /// Create a regular file when creating a missing entry.
    Regular,
    /// Create a socket inode when creating a missing entry.
    Socket,
}

impl From<OpenCreateKind> for CreateSpec<'static> {
    fn from(kind: OpenCreateKind) -> Self {
        match kind {
            OpenCreateKind::Regular => Self::Regular,
            OpenCreateKind::Socket => Self::Socket,
        }
    }
}

/// A directory node with cache state and an optional mountpoint attachment.
pub struct DirNode {
    pending: pending::PendingDirectory,
    permanently_empty: bool,
    ops: Arc<dyn DirNodeOps>,
    cache: RawSpinLock<DirectoryCache>,
    this: Option<WeakDirEntry>,
    pub(crate) mountpoint: RawSpinLock<Option<Arc<Mountpoint>>>,
}

impl Deref for DirNode {
    type Target = dyn NodeOps;

    fn deref(&self) -> &Self::Target {
        &*self.ops
    }
}

impl From<DirNode> for Arc<dyn NodeOps> {
    fn from(node: DirNode) -> Self {
        node.ops.clone()
    }
}

impl DirNode {
    /// Wraps `ops` with an empty dentry cache and no mountpoint.
    pub fn new(ops: Arc<dyn DirNodeOps>) -> Self {
        Self {
            pending: pending::PendingDirectory::new(),
            permanently_empty: ops.is_permanently_empty(),
            this: None,
            ops,
            cache: RawSpinLock::new_initialized(DirectoryCache::default()),
            mountpoint: RawSpinLock::new_initialized(None),
        }
    }

    /// Returns the underlying directory operations object.
    pub fn inner(&self) -> &Arc<dyn DirNodeOps> {
        &self.ops
    }

    /// Downcasts the directory operations to a concrete backend type.
    ///
    /// Returns [`VfsError::InvalidInput`] when the node is not an instance of `T`.
    pub fn downcast<T: DirNodeOps>(&self) -> VfsResult<Arc<T>> {
        self.ops
            .clone()
            .into_any()
            .downcast()
            .map_err(|_| VfsError::InvalidInput)
    }

    pub(super) fn with_entry(mut self, entry: WeakDirEntry) -> Self {
        self.this = Some(entry);
        self
    }

    /// Looks up a directory entry by name.
    pub fn lookup(&self, name: &str) -> VfsResult<DirEntry> {
        self.prepare_namespace_lookup(name)?;
        self.lookup_from_origin_in(self.filesystem().domain().read_namespace().access(), name)
    }

    /// Reads directory entries from `cursor` into `sink` and returns the count.
    pub fn read_dir(
        &self,
        cursor: DirectoryCursor,
        sink: &mut dyn DirEntrySink,
    ) -> VfsResult<usize> {
        self.ops.read_dir(cursor, sink)
    }

    /// Reads a batch after any pending native name mutation has settled.
    pub async fn read_dir_async(
        &self,
        cursor: DirectoryCursor,
        sink: &mut dyn DirEntrySink,
    ) -> VfsResult<usize> {
        self.wait_available().await?;
        self.ops.read_dir_async(cursor, sink).await
    }

    /// Creates filesystem-private state for one open directory description.
    pub fn open_directory_read_state(&self) -> VfsResult<Box<dyn DirectoryReadState>> {
        self.ops.open_directory_read_state()
    }

    /// Reads entries while retaining state owned by one open description.
    pub fn read_dir_with_state(
        &self,
        state: &mut dyn DirectoryReadState,
        cursor: DirectoryCursor,
        sink: &mut dyn DirEntrySink,
    ) -> VfsResult<usize> {
        self.ops.read_dir_with_state(state, cursor, sink)
    }

    /// Creates a link to a node.
    pub fn link(&self, name: &str, node: &DirEntry) -> VfsResult<DirEntry> {
        self.prepare_namespace_lookup(name)?;
        self.link_in(
            &mut self.filesystem().domain().write_namespace(),
            name,
            node,
        )
        .into_result()
    }

    /// Unlinks a directory entry by name.
    pub fn unlink(&self, name: &str, is_dir: bool) -> VfsResult<()> {
        self.prepare_namespace_lookup(name)?;
        self.unlink_in(
            &mut self.filesystem().domain().write_namespace(),
            name,
            is_dir,
        )
        .status
    }

    /// Returns the structural guarantee captured at construction.
    pub fn is_permanently_empty(&self) -> bool {
        self.permanently_empty
    }

    /// Checks whether the directory currently has children.
    pub fn has_children(&self) -> VfsResult<bool> {
        self.ops.has_children()
    }

    /// Checks emptiness without reacquiring the namespace gate.
    pub fn has_children_in(&self, access: crate::NamespaceAccess<'_>) -> VfsResult<bool> {
        self.ops.has_children_in(access)
    }

    /// Creates a directory entry with all of its inode-specific information.
    pub fn create(
        &self,
        name: &str,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> VfsResult<DirEntry> {
        self.prepare_namespace_lookup(name)?;
        self.create_in(
            &mut self.filesystem().domain().write_namespace(),
            name,
            spec,
            attr,
        )
        .into_result()
    }

    /// Renames a directory entry with ordinary replacement semantics.
    pub fn rename(&self, src_name: &str, dst_dir: &Self, dst_name: &str) -> VfsResult<()> {
        self.rename_with_options(src_name, dst_dir, dst_name, RenameOptions::REPLACE)
    }

    /// Renames a directory entry with typed `renameat2` behavior.
    pub fn rename_with_options(
        &self,
        src_name: &str,
        dst_dir: &Self,
        dst_name: &str,
        options: RenameOptions,
    ) -> VfsResult<()> {
        self.prepare_namespace_lookup(src_name)?;
        dst_dir.prepare_namespace_lookup(dst_name)?;
        self.rename_in(
            &mut self.filesystem().domain().write_namespace(),
            src_name,
            dst_dir,
            dst_name,
            options,
        )?
        .status
    }

    /// Returns the mountpoint associated with this directory, if any.
    pub fn mountpoint(&self) -> Option<Arc<Mountpoint>> {
        self.mountpoint.lock().clone()
    }

    /// Returns whether this directory has an associated mountpoint.
    pub fn is_mountpoint(&self) -> bool {
        self.mountpoint.lock().is_some()
    }
}

#[cfg(all(test, feature = "host-test"))]
mod tests;
