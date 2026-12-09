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
    path::{DOT, DOTDOT, ValidatedName},
};

mod cache;
use cache::DirectoryCache;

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

    /// Opts an exact-name directory into ordered VFS name publication.
    ///
    /// The backend must report committed mutations separately from completion
    /// errors and must not call the public name operations of an ordered
    /// directory from its lookup or mutation implementations.
    fn has_ordered_names(&self) -> bool {
        false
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

/// The actual rename transition and its pre-commit inode numbers, scoped to
/// the filesystem performing the operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenameCommit {
    Unchanged,
    Moved { source: u64, replaced: Option<u64> },
    Exchanged { source: u64, target: u64 },
}

type RenameMoves<T> = [Option<(T, T)>; 2];

/// Namespace information and completion status from a single rename.
/// Missing commit information does not imply the namespace was unchanged.
#[derive(Debug)]
pub struct RenameReport<T> {
    /// The original operation status, including errors after commit.
    pub status: VfsResult<()>,
    /// The authoritative effect, if the backend or an early no-op knows it.
    pub commit: Option<RenameCommit>,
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
            moves: [None, None],
        }
    }

    pub(crate) fn map<U>(self, mut f: impl FnMut(T) -> U) -> RenameReport<U> {
        RenameReport {
            status: self.status,
            commit: self.commit,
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
    /// instead of calling `publish`; the VFS must not treat that as ordered
    /// publication. Legacy backends return no commit information.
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

fn validate_rebound_moves(
    [forward, reverse]: RenameMoves<DirEntry>,
    source: &DirEntry,
    target: Option<&DirEntry>,
    options: RenameOptions,
) -> RenameMoves<DirEntry> {
    let matches = |pair: &(DirEntry, DirEntry), expected: &DirEntry| {
        pair.0.ptr_eq(expected)
            && !pair.0.ptr_eq(&pair.1)
            && pair.0.inode() == pair.1.inode()
            && core::ptr::addr_eq(pair.0.filesystem(), pair.1.filesystem())
    };
    let forward = forward.filter(|pair| matches(pair, source));
    let reverse = reverse.filter(|pair| target.is_some_and(|target| matches(pair, target)));
    if options.exchange() && (forward.is_none() || reverse.is_none()) {
        [None, None]
    } else {
        [forward, reverse]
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

pub struct DirNode {
    ops: Arc<dyn DirNodeOps>,
    cache: RawSpinLock<DirectoryCache>,
    ordered_names: Option<Mutex<()>>,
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
            ordered_names: ops.has_ordered_names().then(|| Mutex::new(())),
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

    pub(super) fn has_ordered_names(&self) -> bool {
        self.ordered_names.is_some()
    }

    // Ordered publication for native backends only. Unmigrated backends may recurse
    // into VFS operations and must not take this lock around their callbacks.
    fn lock_names(&self) -> Option<MutexGuard<'_, ()>> {
        self.ordered_names.as_ref().map(Mutex::lock)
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
        ValidatedName::parse(name)?;

        let names = self.lock_names();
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
        let validated = ValidatedName::parse(name)?;
        let entry;
        let names = self.lock_names();
        entry = self.lookup_and_cache(validated)?;
        match (entry.is_dir(), is_dir) {
            (true, false) => return Err(VfsError::IsADirectory),
            (false, true) => return Err(VfsError::NotADirectory),
            _ => {}
        }

        let change = entry.begin_name_change()?;
        let outcome = self.ops.mut_ops()?.unlink_with_outcome(name, is_dir);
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
        outcome.into_result()
    }

    /// Returns whether the directory contains children.
    pub fn has_children(&self) -> VfsResult<bool> {
        self.ops.has_children()
    }

    /// Creates a directory entry with all of its inode-specific information.
    pub fn create(
        &self,
        name: &str,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> VfsResult<DirEntry> {
        let name = ValidatedName::parse(name)?;
        let names = self.lock_names();
        let installed = self
            .ops
            .mut_ops()?
            .create_with_outcome(name, spec, attr)
            .inspect_err(|_| self.invalidate_missing_entries())?;
        let retired = self.install_committed(name.as_str().to_owned(), installed.entry.clone());
        drop(names);
        drop(retired);
        installed.into_result()
    }

    fn transfer_cached_state(source: DirEntry, destination: &DirEntry) {
        let user_data = {
            let mut source_data = source.user_data();
            mem::take(source_data.deref_mut())
        };
        *destination.user_data().deref_mut() = user_data;
        if let (Ok(source_dir), Ok(destination_dir)) = (source.as_dir(), destination.as_dir()) {
            // Child entries retain parent references and must be looked up
            // again, but the mountpoint belongs to the moved directory.
            let mountpoint = mem::take(source_dir.mountpoint.lock().deref_mut());
            *destination_dir.mountpoint.lock().deref_mut() = mountpoint;
        }
    }

    fn update_cache_after_rename(
        &self,
        source_name: ValidatedName<'_>,
        dst_dir: &Self,
        target_name: ValidatedName<'_>,
        options: RenameOptions,
    ) -> RenameMoves<DirEntry> {
        let src_name = source_name.as_str();
        let dst_name = target_name.as_str();
        let (source_entry, target_entry) = if core::ptr::eq(self, dst_dir)
            && self.ops.is_cacheable_child(src_name)
            && self.ops.is_cacheable_child(dst_name)
        {
            let mut children = self.cache.lock();
            children.remove_renamed(src_name, dst_name)
        } else {
            (
                self.remove_cache_after_mutation(src_name),
                dst_dir.remove_cache_after_mutation(dst_name),
            )
        };

        let rebind = |before: Option<DirEntry>, parent: &DirNode, name: ValidatedName<'_>| {
            let before = before?;
            if !parent.ops.is_cacheable_child(name.as_str()) {
                return None;
            }
            let after = parent.ops.lookup(name).ok()?;
            Self::transfer_cached_state(before.clone(), &after);
            parent.insert_cache(name.as_str().to_owned(), after.clone());
            Some((before, after))
        };
        let forward = rebind(source_entry, dst_dir, target_name);
        let reverse = if options.exchange() {
            rebind(target_entry, self, source_name)
        } else {
            Self::forget_removed_entry(target_entry);
            None
        };
        [forward, reverse]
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

        // Take at most two native directory gates, in address order. A
        // legacy backend must not be called while an ordered gate is held.
        let (src, destination);
        let both_ordered = self.has_ordered_names() && dst_dir.has_ordered_names();
        let same_dir = core::ptr::eq(self, dst_dir);
        let names = both_ordered.then(|| {
            let (first, second) = if core::ptr::from_ref(self) <= core::ptr::from_ref(dst_dir) {
                (self, dst_dir)
            } else {
                (dst_dir, self)
            };
            (first.lock_names(), (!same_dir).then(|| second.lock_names()))
        });
        let mut former_position = None;
        let mut retired = None;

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
            return Ok(RenameReport::unchanged());
        }

        let source_change = src.begin_name_change()?;
        let target_change = destination
            .as_ref()
            .map(DirEntry::begin_name_change)
            .transpose()?;
        let observed = (src.inode(), destination.as_ref().map(DirEntry::inode));
        let local_regular = core::ptr::eq(self, dst_dir)
            && src_name != dst_name
            && self.ops.is_cacheable_child(src_name)
            && self.ops.is_cacheable_child(dst_name)
            && src.node_type() == NodeType::RegularFile
            && destination
                .as_ref()
                .is_none_or(|entry| entry.node_type() == NodeType::RegularFile);
        let mut published = false;
        let mut reported = None;
        let stable = both_ordered && local_regular && !options.whiteout();
        let mut moves = [None, None];
        let status = self
            .ops
            .mut_ops()?
            .rename_with_publication(src_name, dst_dir, dst_name, options, &mut |commit| {
                reported = Some(commit);
                if stable {
                    return;
                }
                published = commit == RenameCommit::Unchanged;
            })
            .map(|completion| {
                if reported.is_none() {
                    reported = completion;
                }
            });
        if stable && let Some(commit) = reported {
            if commit.matches_entries(observed) {
                let exchange = matches!(commit, RenameCommit::Exchanged { .. });
                let parent = src.parent().expect("validated entry has a parent");
                former_position = Some(src.relocate(parent.clone(), dst_name.into()));
                if let Some(target) = &destination {
                    if exchange {
                        target.relocate(parent, src_name.into());
                    } else {
                        target.disconnect();
                    }
                }
                retired = Some(self.publish_stable_rename(
                    [src_name.to_owned(), dst_name.to_owned()],
                    [destination.as_ref().filter(|_| exchange), Some(&src)],
                ));
                published = true;
            } else if commit == RenameCommit::Unchanged {
                published = true;
            }
        }
        if !published {
            if reported == Some(RenameCommit::Unchanged) {
                return Ok(RenameReport {
                    status,
                    commit: reported,
                    moves,
                });
            }
            if status.is_ok() {
                let rebound = self.update_cache_after_rename(source, dst_dir, target, options);
                // A refreshed name can supply a replacement dentry, never
                // evidence that the backend performed this rename.
                if reported.is_some_and(|commit| commit.matches_entries(observed)) {
                    moves = validate_rebound_moves(rebound, &src, destination.as_ref(), options);
                }
            } else {
                self.invalidate_missing_entries();
                dst_dir.invalidate_missing_entries();
            }
        }
        drop((source_change, target_change));
        drop(names);
        drop((retired, former_position));
        Ok(RenameReport {
            status,
            commit: reported,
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
