//! Directory operations, namespace mutations, and cached name resolution.

use alloc::{borrow::ToOwned, boxed::Box, sync::Arc};
use core::{
    any::Any,
    mem,
    ops::{Deref, DerefMut},
};

use ax_sync::{Mutex, MutexGuard};

use super::{DirEntry, FileExtentMap, FileExtentTarget};
use crate::{
    DeviceId, Mountpoint, NodeOps, NodePermission, NodeType, RawSpinLock, VfsError, VfsResult,
    WeakDirEntry,
    path::{DOT, DOTDOT, ValidatedName},
};

mod cache;
mod create;
mod transaction;
use cache::DirectoryCache;
pub(crate) use cache::SlotReservation;
pub use create::CreateOutcome;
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
    pub const START: Self = Self::new(0);

    pub const fn new(offset: u64) -> Self {
        Self {
            offset,
            continuation: 0,
            observed_change_attribute: None,
        }
    }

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

    pub const fn offset(self) -> u64 {
        self.offset
    }

    pub const fn continuation(self) -> u64 {
        self.continuation
    }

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
    pub const REPLACE: Self = Self::new(false, false, false);
    pub const NO_REPLACE: Self = Self::new(true, false, false);
    pub const EXCHANGE: Self = Self::new(false, true, false);
    pub const WHITEOUT: Self = Self::new(false, false, true);
    pub const WHITEOUT_NO_REPLACE: Self = Self::new(true, false, true);

    const fn new(no_replace: bool, exchange: bool, whiteout: bool) -> Self {
        Self {
            no_replace,
            exchange,
            whiteout,
        }
    }

    pub const fn no_replace(self) -> bool {
        self.no_replace
    }

    pub const fn exchange(self) -> bool {
        self.exchange
    }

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
    Regular,
    Directory,
    Symlink { target: &'a str },
    Fifo,
    Socket,
    CharacterDevice(DeviceId),
    BlockDevice(DeviceId),
}

impl CreateSpec<'_> {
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
    pub permission: NodePermission,
    pub uid: u32,
    pub gid: u32,
}

impl CreateAttr {
    pub const fn new(permission: NodePermission, uid: u32, gid: u32) -> Self {
        Self {
            permission,
            uid,
            gid,
        }
    }
}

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

    /// Lookups a directory entry by name.
    fn lookup(&self, name: ValidatedName<'_>) -> VfsResult<DirEntry>;

    /// Domain of a directory using the domain transaction entry points.
    ///
    /// This migration hook will be replaced by `FilesystemOps::domain`.
    fn namespace_domain(&self) -> Option<&Arc<crate::VfsDomain>> {
        None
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

    /// Resolves a validated spelling to the canonical native slot key.
    ///
    /// For a missing name, return the key which would be installed. Folded
    /// names and aliases must be resolved by the native naming rules.
    fn name_key(
        &self,
        _access: crate::NamespaceAccess<'_>,
        name: ValidatedName<'_>,
    ) -> VfsResult<NameKey> {
        Ok(NameKey::exact(name))
    }

    /// Loads the object in a canonical slot, without taking a namespace guard.
    /// Layered directories must propagate `access` to their backing layers.
    fn lookup_in(
        &self,
        _access: crate::NamespaceAccess<'_>,
        _key: &NameKey,
    ) -> VfsResult<DirEntry> {
        Err(VfsError::OperationNotSupported)
    }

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
    /// each call to [`DirNode::lookup`] will end up calling [`lookup`].
    /// Implementations should take care to handle cases where [`lookup`] is
    /// called multiple times for the same name.
    fn is_cacheable(&self) -> bool {
        true
    }

    /// Returns whether a child may be cached. Mixed directories can keep
    /// stable mount points cached while resolving changing entries on demand.
    fn is_cacheable_child(&self, _name: &str) -> bool {
        self.is_cacheable()
    }

    /// Opts exact-name directories into one filesystem-local publication gate.
    ///
    /// Every directory of this filesystem must return the same gate. Lookup
    /// and mutation callbacks (including storage and completion) must not
    /// reenter VFS pathname operations. Mutations must report their real
    /// effects, including on completion errors. In particular, ordered
    /// unlink must report [`UnlinkOutcome::Removed`] or
    /// [`UnlinkOutcome::Unchanged`], and rename must report its transition
    /// using [`RenameCommit`]. Backing name changes must participate in this
    /// gate so a rename acts on the bindings selected under it.
    fn ordered_namespace(&self) -> Option<&Arc<Mutex<()>>> {
        None
    }

    /// Optional owner-bound admission for an exact expected or missing name. The owner
    /// must retain canonical identity and arbitrate all namespace writers,
    /// including callers that do not enter through this VFS directory cache.
    fn observe_native_name(
        &self,
        _name: ValidatedName<'_>,
        _expected: Option<&DirEntry>,
    ) -> Result<Option<Box<dyn crate::NativeNameObservationOps>>, crate::TerminalSlotError> {
        Ok(None)
    }

    /// Returns a cache-only version for confirmed missing names, if supported.
    ///
    /// Opt in only when names use exact matching, lookup errors are independent
    /// of caller credentials, and every namespace change updates this version
    /// across all aliases of the directory inode. It must not perform I/O or
    /// wait for filesystem exclusion. Unavailable or transaction-private state
    /// returns `None`, forcing authoritative lookup. Errors must be propagated.
    /// This has no effect when [`Self::is_cacheable`] returns `false`.
    fn negative_cache_generation(&self) -> VfsResult<Option<u64>> {
        Ok(None)
    }

    /// Returns whether this directory has child entries relevant to rmdir.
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

    /// Returns the directory's mutation operations or the reason it cannot be changed.
    fn mut_ops(&self) -> VfsResult<&dyn DirMutOps> {
        Err(VfsError::OperationNotPermitted)
    }
}

/// The namespace effect of an unlink, independent of its completion status.
///
/// A removed name need not be durable yet. An error from post-removal work
/// does not undo the live namespace change.
#[derive(Debug)]
#[must_use]
pub enum UnlinkOutcome {
    /// The name was removed. Completion includes any required post-removal
    /// cleanup and persistence.
    Removed(VfsResult<()>),
    /// The operation failed before changing the name.
    Unchanged(VfsError),
    /// A legacy backend failed without reporting its namespace effect.
    ///
    /// This does not certify that the name is still linked. It is only for
    /// backends not yet migrated to explicit mutation reporting.
    Unreported(VfsError),
}

impl UnlinkOutcome {
    /// Returns the original operation status without describing its effect.
    pub fn into_result(self) -> VfsResult<()> {
        match self {
            Self::Removed(result) => result,
            Self::Unchanged(error) | Self::Unreported(error) => Err(error),
        }
    }
}

/// A rejection before invoking the backing unlink operation.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ObservedUnlinkError {
    /// This name cannot be certified as an ordered backing slot.
    #[error("observed backing unlink is not supported for this slot")]
    Unsupported,
    /// The parent or the object at the observed name has changed.
    #[error("observed backing unlink no longer matches its slot")]
    Reobserve,
    /// A lookup, mount restriction, or mutation guard rejected the unlink.
    /// An active slot or mount-name reservation reports `ResourceBusy`.
    #[error(transparent)]
    Rejected(VfsError),
}

impl ObservedUnlinkError {
    fn into_vfs_error(self) -> VfsError {
        match self {
            Self::Unsupported => VfsError::OperationNotSupported,
            Self::Reobserve => VfsError::NotFound,
            Self::Rejected(error) => error,
        }
    }
}

/// The actual rename transition and its pre-commit inode numbers, scoped to
/// the filesystem performing the operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenameCommit {
    /// A known no-op or rejection before changing the backing names.
    Unchanged,
    Moved {
        source: u64,
        replaced: Option<u64>,
    },
    Exchanged {
        source: u64,
        target: u64,
    },
}

type RenameMoves<T> = [Option<(T, T)>; 2];

/// Effect on a backing name at the rename publication point.
///
/// Compare object identities across the two slots to distinguish a moved
/// object from a displaced or newly exposed object. These are not lookups of
/// the current names: subsequent mutations can change either binding.
#[derive(Debug)]
#[non_exhaustive]
pub enum RenameSlotEffect<T> {
    /// The operation did not establish an authoritative binding transition.
    Unknown,
    /// This operation did not change the slot.
    Unchanged,
    /// The old binding was taken out of this slot, which is now empty.
    Vacated { previous: T },
    /// A different binding was published at this slot.
    Rebound { previous: Option<T>, current: T },
}

impl<T> RenameSlotEffect<T> {
    fn map<U>(self, f: &mut impl FnMut(T) -> U) -> RenameSlotEffect<U> {
        match self {
            Self::Unknown => RenameSlotEffect::Unknown,
            Self::Unchanged => RenameSlotEffect::Unchanged,
            Self::Vacated { previous } => RenameSlotEffect::Vacated {
                previous: f(previous),
            },
            Self::Rebound { previous, current } => RenameSlotEffect::Rebound {
                previous: previous.map(&mut *f),
                current: f(current),
            },
        }
    }
}

/// Namespace information and completion status from a single rename.
/// Missing commit information does not imply the namespace was unchanged.
#[derive(Debug)]
pub struct RenameReport<T> {
    /// The original operation status, including errors after commit.
    pub status: VfsResult<()>,
    /// The backend transition summary, not evidence of exact VFS bindings.
    pub commit: Option<RenameCommit>,
    /// Authoritative backing-slot effects, source first and target second.
    /// In particular, an unreported or legacy success can leave both unknown.
    pub slots: [RenameSlotEffect<T>; 2],
    /// Verified dentry replacements (source first, then exchange target).
    /// A known commit may have no pair if the objects could not be matched.
    pub moves: RenameMoves<T>,
}

impl<T> RenameReport<T> {
    /// A successful rename known not to have changed the namespace.
    pub fn unchanged() -> Self {
        Self {
            status: Ok(()),
            commit: Some(RenameCommit::Unchanged),
            slots: [RenameSlotEffect::Unchanged, RenameSlotEffect::Unchanged],
            moves: [None, None],
        }
    }

    pub(crate) fn map<U>(self, mut f: impl FnMut(T) -> U) -> RenameReport<U> {
        RenameReport {
            status: self.status,
            commit: self.commit,
            slots: self.slots.map(|slot| slot.map(&mut f)),
            moves: self
                .moves
                .map(|pair| pair.map(|(from, to)| (f(from), f(to)))),
        }
    }
}

impl RenameCommit {
    fn matches_entries(self, entries: (u64, Option<u64>)) -> bool {
        match self {
            Self::Moved { source, replaced } => entries == (source, replaced),
            Self::Exchanged { source, target } => entries == (source, Some(target)),
            Self::Unchanged => false,
        }
    }
}

/// A name installed before post-commit cleanup or persistence completed.
#[derive(Debug)]
#[must_use]
pub struct InstalledEntry {
    pub entry: DirEntry,
    pub status: VfsResult<()>,
}

impl InstalledEntry {
    /// Returns the entry only if both installation and completion succeeded.
    pub fn into_result(self) -> VfsResult<DirEntry> {
        self.status.map(|()| self.entry)
    }
}

/// Mutations supplied by directories that can change their entries.
pub trait DirMutOps: Send + Sync {
    /// Optional owner reclamation before rename or unlink acquires a gate.
    /// Must not change pathname bindings.
    fn prepare_namespace_retirement(&self) {}

    /// Creates and publishes an inode with its initial owner, mode and contents.
    fn create(
        &self,
        name: ValidatedName<'_>,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> VfsResult<DirEntry>;

    /// Creates a link to a node.
    fn link(&self, name: &str, node: &DirEntry) -> VfsResult<DirEntry>;

    /// Reports installation even when an error occurs after publishing the name.
    fn create_with_outcome(
        &self,
        name: ValidatedName<'_>,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> VfsResult<InstalledEntry> {
        self.create(name, spec, attr).map(|entry| InstalledEntry {
            entry,
            status: Ok(()),
        })
    }

    /// Regular-only effect boundary. Legacy errors carry no proof of absence.
    /// Non-regular creation continues to use `create_with_outcome` unchanged.
    fn create_regular_with_outcome(
        &self,
        name: ValidatedName<'_>,
        attr: CreateAttr,
    ) -> CreateOutcome {
        match self.create_with_outcome(name, CreateSpec::Regular, attr) {
            Ok(installed) => CreateOutcome::Installed(installed),
            Err(error) => CreateOutcome::Indeterminate(error),
        }
    }

    /// Reports installation even when an error occurs after publishing the link.
    fn link_with_outcome(&self, name: &str, node: &DirEntry) -> VfsResult<InstalledEntry> {
        self.link(name, node).map(|entry| InstalledEntry {
            entry,
            status: Ok(()),
        })
    }

    /// Unlinks a directory entry by name.
    ///
    /// If the entry is a non-empty directory, it should return `ENOTEMPTY`
    /// error.
    fn unlink(&self, name: &str, is_dir: bool) -> VfsResult<()>;

    /// Unlinks an entry and reports what reached the live namespace.
    ///
    /// Called without a raw cache lock. Implementations may block and must
    /// distinguish errors before and after removal if they can observe both.
    /// The compatibility default preserves old backends until they can report
    /// their effects; it must not be used to certify stable dentry identity.
    fn unlink_with_outcome(&self, name: &str, is_dir: bool) -> UnlinkOutcome {
        match self.unlink(name, is_dir) {
            Ok(()) => UnlinkOutcome::Removed(Ok(())),
            Err(error) => UnlinkOutcome::Unreported(error),
        }
    }

    /// Renames a directory entry, replacing the original entry (dst) if it
    /// already exists.
    ///
    /// If src and dst link to the same file, this should do nothing and return
    /// `Ok(())`.
    ///
    /// The caller should ensure:
    /// - If `src` is a directory, `dst` must not exist or be an empty
    ///   directory.
    /// - If `src` is not a directory, `dst` must not exist or not be a
    ///   directory.
    fn rename(
        &self,
        src_name: &str,
        dst_dir: &DirNode,
        dst_name: &str,
        options: RenameOptions,
    ) -> VfsResult<()>;

    /// Reports the authoritative effect at most once, while the backend still
    /// orders namespace mutations, before cleanup or persistence can fail.
    /// The VFS callback only updates in-memory name slots; it does not call
    /// back into the filesystem, drop the final inode owner, or perform I/O.
    /// Backends which know the commit only on successful return may return it
    /// instead of calling `publish`. This orders VFS publication only for
    /// directories sharing the outer [`DirNodeOps::ordered_namespace`] gate.
    /// `publish(Unchanged)` can also report a known rejection before mutation.
    /// An absent report does not establish that nothing changed.
    fn rename_with_publication(
        &self,
        src_name: &str,
        dst_dir: &DirNode,
        dst_name: &str,
        options: RenameOptions,
        _publish: &mut dyn FnMut(RenameCommit),
    ) -> VfsResult<Option<RenameCommit>> {
        self.rename(src_name, dst_dir, dst_name, options)
            .map(|()| None)
    }
}

/// Inodes that may be created by an open operation.
#[derive(Clone, Copy, Debug, Default)]
pub enum OpenCreateKind {
    #[default]
    Regular,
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

/// Options for opening (or creating) a directory entry.
///
/// See [`DirNode::open_file`] for more details.
#[derive(Debug, Clone)]
pub struct OpenOptions {
    pub create: bool,
    pub create_new: bool,
    pub create_kind: OpenCreateKind,
    pub permission: NodePermission,
    pub user: Option<(u32, u32)>, // (uid, gid)
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self {
            create: false,
            create_new: false,
            create_kind: OpenCreateKind::Regular,
            permission: NodePermission::default(),
            user: None,
        }
    }
}

struct RenameSlot<'a, E> {
    directory: &'a DirNode,
    parent: &'a DirEntry,
    name: ValidatedName<'a>,
    entry: E,
}

struct OrderedRename<'a> {
    source: RenameSlot<'a, &'a DirEntry>,
    target: RenameSlot<'a, Option<&'a DirEntry>>,
    exchange: bool,
    retired_positions: &'a mut [Option<super::DentryPosition>; 2],
}

pub struct DirNode {
    ops: Arc<dyn DirNodeOps>,
    cache: RawSpinLock<DirectoryCache>,
    ordered_names: Option<Arc<Mutex<()>>>,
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
    pub fn new(ops: Arc<dyn DirNodeOps>) -> Self {
        Self {
            ordered_names: ops.ordered_namespace().cloned(),
            this: None,
            ops,
            cache: RawSpinLock::new(DirectoryCache::default()),
            mountpoint: RawSpinLock::new(None),
        }
    }

    pub fn inner(&self) -> &Arc<dyn DirNodeOps> {
        &self.ops
    }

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

    pub(super) fn has_ordered_names(&self) -> bool {
        self.ordered_names.is_some()
    }

    pub(crate) fn shares_ordered_gate(&self, other: &Self) -> bool {
        self.ordered_names
            .as_ref()
            .zip(other.ordered_names.as_ref())
            .is_some_and(|(ours, theirs)| Arc::ptr_eq(ours, theirs))
    }

    // Ordered publication for native backends only. Unmigrated backends may recurse
    // into VFS operations and must not take this lock around their callbacks.
    fn lock_names(&self) -> Option<MutexGuard<'_, ()>> {
        self.ordered_names.as_deref().map(Mutex::lock)
    }

    fn forget_removed_entry(entry: Option<DirEntry>) {
        if let Some(entry) = entry
            && let Ok(dir) = entry.as_dir()
        {
            dir.clear_cached_entries();
        }
    }

    /// Looks up a directory entry by name.
    pub fn lookup(&self, name: &str) -> VfsResult<DirEntry> {
        if let Some(domain) = self.namespace_domain() {
            self.prepare_namespace_lookup(name)?;
            return self.lookup_from_origin_in(domain.read_namespace().access(), name);
        }
        let name = ValidatedName::parse(name)?;
        let _names = self.lock_names();
        self.lookup_and_cache(name)
    }

    pub fn read_dir(
        &self,
        cursor: DirectoryCursor,
        sink: &mut dyn DirEntrySink,
    ) -> VfsResult<usize> {
        self.ops.read_dir(cursor, sink)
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
        if let Some(domain) = self.namespace_domain() {
            self.prepare_namespace_lookup(name)?;
            return self
                .link_in(&mut domain.write_namespace(), name, node)
                .into_result();
        }
        ValidatedName::parse(name)?;

        let names = self.lock_names();
        self.check_mutation_slot(name)?;
        let installed = self
            .ops
            .mut_ops()?
            .link_with_outcome(name, node)
            .inspect_err(|_| self.invalidate_missing_entries())?;
        // Preserve the existing shared data contract for backends without
        // inode-owned user_data.
        let user_data = node.user_data().clone();
        let retired_data = mem::replace(&mut *installed.entry.user_data(), user_data);
        let retired = self.install_committed(name.to_owned(), installed.entry.clone());
        drop(names);
        drop((retired, retired_data));
        installed.into_result()
    }

    /// Unlinks a directory entry by name.
    pub fn unlink(&self, name: &str, is_dir: bool) -> VfsResult<()> {
        if let Some(domain) = self.namespace_domain() {
            self.prepare_namespace_lookup(name)?;
            return self
                .unlink_in(&mut domain.write_namespace(), name, is_dir)
                .status;
        }
        self.unlink_inner(name, is_dir, None)
            .map_err(ObservedUnlinkError::into_vfs_error)?
            .into_result()
    }

    pub(crate) fn unlink_observed(
        &self,
        parent: &DirEntry,
        name: &str,
        expected: &DirEntry,
        is_dir: bool,
    ) -> Result<UnlinkOutcome, ObservedUnlinkError> {
        self.unlink_inner(name, is_dir, Some((parent, expected)))
    }

    fn unlink_inner(
        &self,
        name: &str,
        is_dir: bool,
        observed: Option<(&DirEntry, &DirEntry)>,
    ) -> Result<UnlinkOutcome, ObservedUnlinkError> {
        use ObservedUnlinkError::{Rejected, Reobserve, Unsupported};

        let validated = ValidatedName::parse(name).map_err(Rejected)?;
        if observed.is_some() && (!self.has_ordered_names() || !self.ops.is_cacheable_child(name)) {
            return Err(Unsupported);
        }
        if self.has_ordered_names() {
            self.ops
                .mut_ops()
                .map_err(Rejected)?
                .prepare_namespace_retirement();
        }
        let entry;
        let names = self.lock_names();
        if let Some((parent, _)) = observed {
            self.check_unreserved(name).map_err(Rejected)?;
            if !parent.is_linked() {
                return Err(Reobserve);
            }
        } else {
            self.check_mutation_slot(name).map_err(Rejected)?;
        }
        entry = self.lookup_and_cache(validated).map_err(|error| {
            if observed.is_some() && error == VfsError::NotFound {
                Reobserve
            } else {
                Rejected(error)
            }
        })?;
        if let Some((parent, expected)) = observed {
            if !entry.ptr_eq(expected) {
                return Err(Reobserve);
            }
            if !self.is_backing_entry(name, &entry) {
                return Err(Unsupported);
            }
            if !entry.is_linked_at(parent, name) {
                return Err(Reobserve);
            }
        }
        match (entry.is_dir(), is_dir) {
            (true, false) => return Err(Rejected(VfsError::IsADirectory)),
            (false, true) => return Err(Rejected(VfsError::NotADirectory)),
            _ => {}
        }

        let change = entry.begin_name_change().map_err(Rejected)?;
        let outcome = self
            .ops
            .mut_ops()
            .map_err(Rejected)?
            .unlink_with_outcome(name, is_dir);
        let retired = match outcome {
            UnlinkOutcome::Removed(_) => {
                if names.is_some() {
                    entry.disconnect();
                }
                self.remove_cache_after_mutation(name)
            }
            UnlinkOutcome::Unchanged(_) | UnlinkOutcome::Unreported(_) => {
                self.invalidate_missing_entries();
                None
            }
        };
        drop(change);
        drop(names);
        Self::forget_removed_entry(retired);
        Ok(outcome)
    }

    /// Returns whether the directory contains children.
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
        if let Some(domain) = self.namespace_domain() {
            self.prepare_namespace_lookup(name)?;
            return self
                .create_in(&mut domain.write_namespace(), name, spec, attr)
                .into_result();
        }
        self.create_classified(ValidatedName::parse(name)?, spec, attr)
            .map_err(Self::create_error)?
            .into_result()
    }

    pub(crate) fn publish_native_entry(
        &self,
        name: &str,
        entry: DirEntry,
        previous: Option<&DirEntry>,
    ) -> Option<DirEntry> {
        let names = self.lock_names();
        if let Some(previous) = previous {
            previous.disconnect();
        }
        let retired = self.install_committed(name.into(), entry);
        drop(names);
        retired
    }

    fn transfer_cached_state(source: DirEntry, destination: &DirEntry) {
        // Clone rather than take so any externally retained pre-rename DirEntry
        // (e.g. an O_PATH descriptor) keeps its shared FileUserData owner lease.
        let user_data = source.user_data().clone();
        let replaced = mem::replace(destination.user_data().deref_mut(), user_data);
        drop(replaced);
        if let (Ok(source_dir), Ok(destination_dir)) = (source.as_dir(), destination.as_dir()) {
            // Child entries retain parent references and must be looked up
            // again, but the mountpoint belongs to the moved directory.
            let mountpoint = mem::take(source_dir.mountpoint.lock().deref_mut());
            *destination_dir.mountpoint.lock().deref_mut() = mountpoint;
        }
    }

    fn retire_rename_slots(
        &self,
        source: &str,
        dst_dir: &Self,
        target: &str,
    ) -> (Option<DirEntry>, Option<DirEntry>) {
        if core::ptr::eq(self, dst_dir) {
            self.cache.lock().remove_renamed(source, target)
        } else {
            (
                self.remove_cache_after_mutation(source),
                dst_dir.remove_cache_after_mutation(target),
            )
        }
    }

    // The effect has already been reported by the backend. These lookups
    // materialize replacement wrappers only for callers that still need them.
    fn materialize_legacy_moves(
        &self,
        source: (&DirEntry, ValidatedName<'_>),
        dst_dir: &Self,
        target: (Option<&DirEntry>, ValidatedName<'_>),
        exchange: bool,
    ) -> RenameMoves<DirEntry> {
        let rebind = |before: &DirEntry, parent: &DirNode, name: ValidatedName<'_>| {
            if !parent.ops.is_cacheable_child(name.as_str()) {
                return None;
            }
            let after = parent.lookup_and_cache(name).ok()?;
            if before.inode() != after.inode()
                || !core::ptr::addr_eq(before.filesystem(), after.filesystem())
                || before.ptr_eq(&after)
            {
                return None;
            }
            Self::transfer_cached_state(before.clone(), &after);
            Some((before.clone(), after))
        };
        let forward = rebind(source.0, dst_dir, target.1);
        let reverse = if exchange {
            target.0.and_then(|before| rebind(before, self, source.1))
        } else {
            None
        };
        if exchange && (forward.is_none() || reverse.is_none()) {
            [None, None]
        } else {
            [forward, reverse]
        }
    }

    fn publish_ordered_rename(&self, transition: OrderedRename<'_>) {
        let OrderedRename {
            source,
            target,
            exchange,
            retired_positions,
        } = transition;
        // This gate also covers parent relations: every affected directory
        // remains the same object with the same weak and positive indexes.
        retired_positions[0] = Some(
            source
                .entry
                .relocate(target.parent.clone(), target.name.as_str().into()),
        );
        if let Some(entry) = target.entry {
            if exchange {
                retired_positions[1] =
                    Some(entry.relocate(source.parent.clone(), source.name.as_str().into()));
            } else {
                entry.disconnect();
            }
        }
        if exchange {
            source.directory.install_renamed(
                source.name.as_str().to_owned(),
                target.entry.unwrap().clone(),
            );
        }
        target
            .directory
            .install_renamed(target.name.as_str().to_owned(), source.entry.clone());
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
        if let Some(domain) = self.namespace_domain() {
            self.prepare_namespace_lookup(src_name)?;
            dst_dir.prepare_namespace_lookup(dst_name)?;
            return self
                .rename_in(
                    &mut domain.write_namespace(),
                    src_name,
                    dst_dir,
                    dst_name,
                    options,
                )?
                .status;
        }
        self.rename_report(src_name, dst_dir, dst_name, options)?
            .status
    }

    pub(crate) fn rename_report(
        &self,
        src_name: &str,
        dst_dir: &Self,
        dst_name: &str,
        options: RenameOptions,
    ) -> VfsResult<RenameReport<DirEntry>> {
        let source = ValidatedName::parse(src_name)?;
        let target = ValidatedName::parse(dst_name)?;

        let (src, destination, src_parent, dst_parent);
        let ordered = match (&self.ordered_names, &dst_dir.ordered_names) {
            (Some(source), Some(target)) if Arc::ptr_eq(source, target) => Some(source),
            (None, None) => None,
            _ => return Err(VfsError::CrossesDevices),
        };
        if ordered.is_some() {
            self.ops.mut_ops()?.prepare_namespace_retirement();
        }
        let names = ordered.map(|gate| gate.lock());
        self.check_mutation_slot(src_name)?;
        dst_dir.check_mutation_slot(dst_name)?;

        let mut retired_positions = [None, None];

        src_parent = self.this.as_ref().and_then(WeakDirEntry::upgrade);
        dst_parent = dst_dir.this.as_ref().and_then(WeakDirEntry::upgrade);
        let parents = if names.is_some() {
            let (from, to) = src_parent
                .as_ref()
                .zip(dst_parent.as_ref())
                .ok_or(VfsError::BadState)?;
            // Unlink and replacement disconnect the exact directory object
            // under this same gate. A new directory at its former spelling
            // does not make a retained handle to the old one writable.
            if !from.is_linked() || !to.is_linked() {
                return Err(VfsError::NotFound);
            }
            Some((from, to))
        } else {
            None
        };

        src = self.lookup_and_cache(source)?;
        destination = match dst_dir.lookup_and_cache(target) {
            Ok(destination) => Some(destination),
            Err(VfsError::NotFound) => None,
            Err(error) => return Err(error),
        };
        if options.no_replace() && destination.is_some() {
            return Err(VfsError::AlreadyExists);
        }
        if options.exchange() && destination.is_none() {
            return Err(VfsError::NotFound);
        }
        if !options.exchange()
            && let Some(destination) = &destination
        {
            match (
                src.node_type() == NodeType::Directory,
                destination.node_type() == NodeType::Directory,
            ) {
                (true, false) => return Err(VfsError::NotADirectory),
                (false, true) => return Err(VfsError::IsADirectory),
                (true, true) if destination.as_dir()?.has_children()? => {
                    return Err(VfsError::DirectoryNotEmpty);
                }
                _ => {}
            }
        }
        if !options.no_replace()
            && !options.whiteout()
            && destination
                .as_ref()
                .is_some_and(|target| target.inode() == src.inode())
        {
            // A same-inode rename is a no-op even for distinct hard links.
            // Neither binding has moved: the VFS has not invoked the backend.
            return Ok(RenameReport::unchanged());
        }

        let source_change = src.begin_name_change()?;
        let target_change = destination
            .as_ref()
            .map(DirEntry::begin_name_change)
            .transpose()?;
        if let Some((from, to)) = parents {
            if src.is_dir() && src.is_ancestor_of(to)? {
                return Err(VfsError::InvalidInput);
            }
            if options.exchange()
                && let Some(target) = &destination
                && target.is_dir()
                && target.is_ancestor_of(from)?
            {
                return Err(VfsError::InvalidInput);
            }
        }

        // A backend which opted into the ordered gate observes these exact
        // names. Certify the actual bindings before calling it; its inode
        // numbers are not object identity evidence.
        let exact_slots = parents.is_some_and(|(from, to)| {
            src.is_ordered_backing_at(from, src_name)
                && self.is_backing_entry(src_name, &src)
                && dst_dir.ops.is_cacheable_child(dst_name)
                && destination.as_ref().is_none_or(|dest| {
                    dest.is_ordered_backing_at(to, dst_name)
                        && dst_dir.is_backing_entry(dst_name, dest)
                })
        });
        let mut reported = None;
        let mut retired = (None, None);
        let mut retire_committed = |commit: RenameCommit| {
            reported = Some(commit);
            if commit != RenameCommit::Unchanged {
                // This runs within the backend's native commit ordering when
                // available. Retain strong owners until all guards are gone.
                retired = self.retire_rename_slots(src_name, dst_dir, dst_name);
            }
        };
        let status = self.ops.mut_ops()?.rename_with_publication(
            src_name,
            dst_dir,
            dst_name,
            options,
            &mut retire_committed,
        );
        let status = status.map(|commit| {
            if let Some(commit) = commit {
                retire_committed(commit);
            }
        });

        let mut moves = [None, None];
        use RenameSlotEffect::{Rebound, Unchanged, Unknown, Vacated};
        let mut slots = [Unknown, Unknown];
        // The gate ties the backend's transition to the preselected slot
        // objects. The legacy summary cannot describe an installed whiteout.
        let ordered_exchange = match (exact_slots, reported) {
            (true, Some(RenameCommit::Moved { replaced, .. }))
                if !options.exchange()
                    && !options.whiteout()
                    && replaced.is_some() == destination.is_some() =>
            {
                Some(false)
            }
            (true, Some(RenameCommit::Exchanged { .. }))
                if options.exchange() && destination.is_some() =>
            {
                Some(true)
            }
            _ => None,
        };
        if let (Some((from, to)), Some(exchange)) = (parents, ordered_exchange) {
            self.publish_ordered_rename(OrderedRename {
                source: RenameSlot {
                    directory: self,
                    parent: from,
                    name: source,
                    entry: &src,
                },
                target: RenameSlot {
                    directory: dst_dir,
                    parent: to,
                    name: target,
                    entry: destination.as_ref(),
                },
                exchange,
                retired_positions: &mut retired_positions,
            });
            let source_effect = if let (true, Some(other)) = (exchange, &destination) {
                Rebound {
                    previous: Some(src.clone()),
                    current: other.clone(),
                }
            } else {
                Vacated {
                    previous: src.clone(),
                }
            };
            slots = [
                source_effect,
                Rebound {
                    previous: destination.clone(),
                    current: src.clone(),
                },
            ];
        } else if exact_slots && reported == Some(RenameCommit::Unchanged) {
            slots = [Unchanged, Unchanged];
        } else if parents.is_none()
            && let Some(effect) = reported.filter(|effect| {
                effect.matches_entries((src.inode(), destination.as_ref().map(DirEntry::inode)))
            })
        {
            // Only unordered callers retain the historical replacement
            // wrappers. They are not backing-slot identity evidence.
            moves = self.materialize_legacy_moves(
                (&src, source),
                dst_dir,
                (destination.as_ref(), target),
                matches!(effect, RenameCommit::Exchanged { .. }),
            );
        } else if reported.is_none() {
            if status.is_ok() {
                // Refresh affected slots, but only legacy directories may
                // transfer cache state to compatibility wrappers. A missing
                // effect from an ordered backend cannot certify publication.
                retired = self.retire_rename_slots(src_name, dst_dir, dst_name);
                if names.is_none()
                    && let Some(before) = &retired.0
                    && let Ok(after) = dst_dir.lookup_and_cache(target)
                {
                    Self::transfer_cached_state(before.clone(), &after);
                }
                if names.is_none()
                    && options.exchange()
                    && let Some(before) = &retired.1
                    && let Ok(after) = self.lookup_and_cache(source)
                {
                    Self::transfer_cached_state(before.clone(), &after);
                }
            } else {
                self.invalidate_missing_entries();
                dst_dir.invalidate_missing_entries();
            }
        }
        drop((source_change, target_change));
        drop(names);
        if reported.is_some_and(|effect| matches!(effect, RenameCommit::Moved { .. }))
            || (reported.is_none() && status.is_ok() && !options.exchange())
        {
            Self::forget_removed_entry(retired.1);
        }
        drop((retired.0, retired_positions));
        Ok(RenameReport {
            status,
            commit: reported,
            slots,
            moves,
        })
    }

    /// Opens (or creates) a file in the directory.
    pub fn open_file(&self, name: &str, options: &OpenOptions) -> VfsResult<DirEntry> {
        self.open_file_with_status(name, options)
            .map(|(entry, _)| entry)
    }

    /// Opens (or creates) a file and reports whether this call created it.
    pub fn open_file_with_status(
        &self,
        name: &str,
        options: &OpenOptions,
    ) -> VfsResult<(DirEntry, bool)> {
        self.open_file_checked(name, options, |_| Ok(()))
    }

    pub(crate) fn open_file_checked(
        &self,
        name: &str,
        options: &OpenOptions,
        admit: impl FnOnce(bool) -> VfsResult<()>,
    ) -> VfsResult<(DirEntry, bool)> {
        let validated = ValidatedName::parse(name)?;

        match self.lookup(validated.as_str()) {
            Ok(val) => {
                admit(false)?;
                if options.create_new {
                    return Err(VfsError::AlreadyExists);
                }
                return Ok((val, false));
            }
            Err(VfsError::NotFound) if options.create || options.create_new => {
                admit(true)?;
                if !options.create {
                    return Err(VfsError::NotFound);
                }
            }
            Err(err) => return Err(err),
        }
        let (uid, gid) = options.user.unwrap_or((0, 0));
        if let Some(domain) = self.namespace_domain() {
            self.prepare_namespace_lookup(name)?;
            let mut txn = domain.write_namespace();
            let outcome = self.create_in(
                &mut txn,
                name,
                options.create_kind.into(),
                CreateAttr::new(options.permission, uid, gid),
            );
            if !options.create_new
                && matches!(outcome.effect, InstallEffect::Unchanged)
                && outcome.status == Err(VfsError::AlreadyExists)
            {
                return self
                    .lookup_in(txn.access(), name)
                    .map(|entry| (entry, false));
            }
            return outcome.into_result().map(|entry| (entry, true));
        }

        if matches!(options.create_kind, OpenCreateKind::Regular) {
            return match self.create_classified(
                validated,
                CreateSpec::Regular,
                CreateAttr::new(options.permission, uid, gid),
            ) {
                // Completion failure is already terminal, even AlreadyExists.
                Ok(installed) => installed.into_result().map(|entry| (entry, true)),
                Err(crate::TerminalSlotError::Rejected(VfsError::AlreadyExists))
                    if !options.create_new =>
                {
                    self.lookup(validated.as_str()).map(|entry| (entry, false))
                }
                Err(error) => Err(Self::create_error(error)),
            };
        }
        let entry = match self.create(
            name,
            options.create_kind.into(),
            CreateAttr::new(options.permission, uid, gid),
        ) {
            Ok(entry) => (entry, true),
            Err(VfsError::AlreadyExists) if !options.create_new => {
                (self.lookup(validated.as_str())?, false)
            }
            Err(err) => return Err(err),
        };
        Ok(entry)
    }

    pub fn mountpoint(&self) -> Option<Arc<Mountpoint>> {
        self.mountpoint.lock().clone()
    }

    pub fn is_mountpoint(&self) -> bool {
        self.mountpoint.lock().is_some()
    }
}

#[cfg(all(test, feature = "host-test"))]
mod tests;
