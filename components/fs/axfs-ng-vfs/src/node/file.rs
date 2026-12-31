use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::ops::{Deref, Range};

use super::NodeOps;
use crate::{VfsError, VfsResult};

/// Specifies whether preallocation may extend the visible file size.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PreallocationMode {
    /// Reserve storage and extend the file to cover the requested range.
    ExtendSize,
    /// Reserve storage without changing the visible file size.
    KeepSize,
}

/// One storage or mapping operation applied to a regular-file byte range.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileRangeOperation {
    /// Reserve backing storage for the range according to the selected mode.
    Allocate(
        /// Whether allocation may extend the visible file size.
        PreallocationMode,
    ),
    /// Deallocate the range while keeping its bytes readable as zero.
    PunchHole,
    /// Zero the range according to the selected allocation mode.
    ZeroRange(
        /// Whether zeroing may extend the visible file size.
        PreallocationMode,
    ),
    /// Remove the range and shift following file data left.
    CollapseRange,
    /// Insert a hole at the range start and shift following file data right.
    InsertRange,
}

/// Initial state of one inode's data cache.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileCacheLayout {
    /// Visible length when the cache is installed.
    pub size: u64,
    /// Largest representable file length, independent of available space.
    /// The backend must keep this bound valid while the cache is live.
    pub max_size: u64,
}

/// Effects visible to a cache before a byte-range operation is submitted.
/// The caller holds layout admission until it can publish or recover the edit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileRangePlan {
    /// Length to publish only after a successful operation.
    pub size: u64,
    /// Bytes to retire, including any exposed EOF gap or relocated suffix.
    pub affected: Range<u64>,
}

impl FileRangeOperation {
    /// Plans ordinary byte-range semantics. A backend with stricter layout
    /// rules can supply its own plan through [`RegularFileOps::plan_range`].
    pub fn plan(self, size: u64, bytes: Range<u64>) -> VfsResult<FileRangePlan> {
        let Range { start, end } = bytes;
        if start >= end {
            return Err(VfsError::InvalidInput);
        }
        let len = end - start;
        let target = match self {
            Self::CollapseRange if end < size => size - len,
            Self::InsertRange if start < size => {
                size.checked_add(len).ok_or(VfsError::FileTooLarge)?
            }
            Self::CollapseRange | Self::InsertRange => return Err(VfsError::InvalidInput),
            Self::Allocate(PreallocationMode::ExtendSize)
            | Self::ZeroRange(PreallocationMode::ExtendSize) => end.max(size),
            _ => size,
        };
        let affected = match self {
            Self::Allocate(_) => size..target,
            Self::CollapseRange | Self::InsertRange => start..size,
            Self::PunchHole | Self::ZeroRange(_) => start.min(size)..end.min(target),
        };
        Ok(FileRangePlan {
            size: target,
            affected,
        })
    }
}

/// Allocation state of one file-to-device extent mapping.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileExtentState {
    /// The extent contains initialized file data.
    Initialized,
    /// The extent is preallocated but has not been written and reads as zero.
    Unwritten,
    /// File data is stored inline in the inode rather than in an allocated block.
    Inline,
}

/// Mapping namespace selected for a file extent query.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileExtentTarget {
    /// The file's data mapping namespace.
    Data,
    /// Storage used for the file's extended attributes.
    ExtendedAttributes,
}

/// One byte-addressed extent mapping returned by a filesystem backend.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileExtent {
    /// Logical byte offset of the extent within the file.
    pub logical_start: u64,
    /// Physical byte offset of the extent within the selected target.
    pub physical_start: u64,
    /// Length of the extent in bytes.
    pub length: u64,
    /// Allocation state of the mapped extent.
    pub state: FileExtentState,
    /// Whether adjacent legacy indirect block mappings were merged.
    pub merged: bool,
}

/// Bounded result of a file extent query.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileExtentMap {
    /// Materialized extent records, truncated to the caller's limit when needed.
    pub extents: alloc::vec::Vec<FileExtent>,
    /// Number of mappings reported by the query; may exceed `extents.len()` in count-only mode.
    pub mapped_extents: usize,
    /// Whether the query reached the final mapping in the requested range.
    pub complete: bool,
}

bitflags::bitflags! {
    /// Data access already authorized for one regular-file open.
    ///
    /// An empty mode preserves status-only opens. Path-only opens do not call
    /// the open hook, and append or truncate does not add write access here.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct OpenAccess: u8 {
        /// The description permits reads.
        const READ = 1;
        /// The description permits writes.
        const WRITE = 2;
    }
}

/// Backing storage held while a buffered write is publishing dirty pages.
/// Dropping the token returns only unpublished blocks, including on cancellation.
pub trait CachedWriteReservation: Send {
    /// Commit backing for all dirty pages before this exclusive byte offset.
    fn publish_through(&mut self, end: u64);
}

/// Optional admission token for a cache that writes back complete pages.
pub type CachedWriteBacking = Option<Box<dyn CachedWriteReservation>>;

/// Select who owns the allocations when a combined growth commits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GrowthTarget {
    /// Return unpublished claims to the caller. Losing the result releases them.
    Caller,
    /// The inode already owns the complete pending data. Publish the claims
    /// with the new EOF, even if the caller stops waiting for completion.
    PreparedPages,
}

/// An optional, not-yet-started extension of a cache-backed file.
///
/// The cache consumes this plan in place of set_len, after preparing the
/// mapping change. Dropping it beforehand must have no effect. Completion
/// must publish both the new EOF and the backing for the specified range,
/// or neither. After cancellation, settle_layout must wait for any pending
/// publication. Unpublished claims must be returned even if the caller
/// never receives the result.
pub trait CachedWriteGrowth: Send {
    /// Commit a prepared extension to the selected owner.
    fn commit(self: Box<Self>, target: GrowthTarget) -> VfsResult<CachedWriteBacking>;

    /// Asynchronous counterpart of [`Self::commit`]. In prepared mode the
    /// backend must transfer the claims before releasing resize exclusion.
    fn commit_async(
        self: Box<Self>,
        target: GrowthTarget,
    ) -> crate::VfsFuture<'static, CachedWriteBacking>;
}

/// One page-cache writeback round on a single file. Each call transfers
/// ownership of a contiguous snapshot. Calls are sequential but may be sparse.
/// Success covers every byte. Failure or cancellation leaves the snapshot
/// dirty for retry. A subsequent file sync is the durability boundary.
///
/// Dropping the round must be safe after any prefix. An implementation that
/// submits I/O must retain its data and layout until that I/O has finished.
pub trait FileWriteback: Send {
    /// Write the complete snapshot at its original byte offset.
    fn write(&mut self, offset: u64, bytes: Vec<u8>) -> VfsResult<()>;

    /// Asynchronous counterpart of [`Self::write`].
    fn write_async(&mut self, offset: u64, bytes: Vec<u8>) -> crate::VfsFuture<'_, ()>;
}

/// Byte-addressed regular-file operations implemented by filesystem backends.
pub trait RegularFileOps: NodeOps {
    /// Samples the initial length and storage limit together on a cache miss.
    fn cache_layout(&self) -> VfsResult<FileCacheLayout> {
        Ok(FileCacheLayout {
            size: self.len()?,
            max_size: i64::MAX as u64,
        })
    }

    /// Async backends should fetch the same layout without blocking the caller.
    fn cache_layout_async(&self) -> crate::VfsFuture<'_, FileCacheLayout> {
        Box::pin(async move { self.cache_layout() })
    }

    /// Creates operations for one new open file description after access checks.
    ///
    /// The original location keeps pathname, mount and inode identity. New opens
    /// get independent operations; duplicated handles share them. `None` keeps
    /// inode-owned operations. Path-only opens never invoke this hook.
    fn open(&self, _access: OpenAccess) -> VfsResult<Option<FileNode>> {
        Ok(None)
    }

    /// Pins this native file's data owner without resolving a name.
    ///
    /// The returned node must be this exact object. Its native length, data,
    /// writeback-policy and sync operations must use held state, never pathname
    /// lookup, namespace mutation, or implicit copy-up. This does not certify
    /// the filesystem's underlying device stack: a consumer that nests I/O must
    /// separately retain and validate that stack's prepared backing leases.
    ///
    /// Layered files must first prepare their actual backing at a higher layer,
    /// then pin that backing instead of returning a pathname-aware wrapper.
    /// Unknown providers are deliberately unsupported.
    fn pin_data(self: Arc<Self>) -> VfsResult<FileNode> {
        Err(VfsError::OperationNotSupported)
    }

    /// Reads a number of bytes starting from a given offset.
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize>;

    /// Opt into inode-wide timestamps. The cache records a successful
    /// dirty publication here. The provider projects this value in stat,
    /// orders it before later metadata changes and persists it during
    /// writeback. Direct writes must already update the inode themselves.
    /// All names of the same inode must return the same state.
    fn buffered_times(&self) -> Option<&crate::BufferedFileTimes> {
        None
    }

    /// Whether dirty publication requires backing admission, including
    /// shared writable mapping faults.
    fn needs_cached_write_reservation(&self) -> bool {
        false
    }

    /// Acquire backing for the page-aligned start and EOF-clipped end of
    /// a buffered write. Providers without admission keep their existing path.
    fn reserve_cached_write(&self, _start: u64, _end: u64) -> VfsResult<CachedWriteBacking> {
        Ok(None)
    }

    /// Asynchronous counterpart of [`Self::reserve_cached_write`].
    fn reserve_cached_write_async(
        &self,
        start: u64,
        end: u64,
    ) -> crate::VfsFuture<'_, CachedWriteBacking> {
        Box::pin(async move { self.reserve_cached_write(start, end) })
    }

    /// Optionally combine backing admission with EOF publication for a
    /// buffered write starting at the old page-aligned EOF. A returned
    /// plan must revalidate the old size when committing the change.
    /// Returning None uses separate reservation and set_len operations.
    fn plan_cached_growth(&self, _old_size: u64, _size: u64) -> Option<Box<dyn CachedWriteGrowth>> {
        None
    }

    /// Optionally consume owned snapshots throughout one cache writeback
    /// round. The default uses the ordinary positional write methods.
    fn begin_writeback(&self) -> Option<Box<dyn FileWriteback + '_>> {
        None
    }

    /// Writes a number of bytes starting from a given offset.
    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize>;

    /// Appends data to the file.
    ///
    /// Returns `(written, offset)` where `written` is the number of bytes
    /// written and `offset` is the new file size.
    fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)>;

    /// Whether the backend owns EOF tail sanitation for this inode.
    ///
    /// When true, synchronous and asynchronous resize (including cached
    /// growth) expose only zeroes in newly visible bytes, even after a
    /// shrink and later extension. On error or cancellation, settlement
    /// must report either the unchanged file or the committed new length
    /// with the retained prefix intact. The cache need not read or write
    /// an absent boundary page. This capability must remain stable.
    fn resize_zeroes_tail(&self) -> bool {
        false
    }

    /// Sets the size of the file.
    fn set_len(&self, len: u64) -> VfsResult<()>;

    /// Validates a range before any writeback, mapping revocation or
    /// release of reservations. This must not block or change file state.
    /// `size` is the visible EOF under layout admission. The backend must
    /// also validate independently when executing the operation.
    fn plan_range(
        &self,
        size: u64,
        bytes: Range<u64>,
        operation: FileRangeOperation,
    ) -> VfsResult<FileRangePlan> {
        operation.plan(size, bytes)
    }

    /// Applies one storage or mapping operation to a byte range.
    fn operate_range(
        &self,
        _offset: u64,
        _len: u64,
        _operation: FileRangeOperation,
    ) -> VfsResult<()> {
        Err(VfsError::OperationNotSupported)
    }

    /// Reserves backing storage for a byte range.
    fn preallocate(&self, offset: u64, len: u64, mode: PreallocationMode) -> VfsResult<()> {
        self.operate_range(offset, len, FileRangeOperation::Allocate(mode))
    }

    /// Applies a range operation asynchronously. After cancellation, both
    /// settlement methods must order later access behind pending publication.
    fn operate_range_async(
        &self,
        offset: u64,
        len: u64,
        operation: FileRangeOperation,
    ) -> crate::VfsFuture<'_, ()> {
        Box::pin(async move { self.operate_range(offset, len, operation) })
    }

    /// Reserves backing storage asynchronously.
    fn preallocate_async(
        &self,
        offset: u64,
        len: u64,
        mode: PreallocationMode,
    ) -> crate::VfsFuture<'_, ()> {
        self.operate_range_async(offset, len, FileRangeOperation::Allocate(mode))
    }

    /// Queries allocated mappings without exposing filesystem disk structs.
    fn map_extents(
        &self,
        _offset: u64,
        _len: u64,
        _target: FileExtentTarget,
        _extent_limit: usize,
    ) -> VfsResult<FileExtentMap> {
        Err(VfsError::OperationNotSupported)
    }
    /// Asynchronous counterpart of [`Self::open`].
    fn open_async(&self, access: OpenAccess) -> crate::VfsFuture<'_, Option<FileNode>> {
        alloc::boxed::Box::pin(async move { self.open(access) })
    }

    /// Asynchronous counterpart of [`Self::read_at`].
    fn read_at_async<'a>(&'a self, buf: &'a mut [u8], offset: u64) -> crate::VfsFuture<'a, usize> {
        alloc::boxed::Box::pin(async move { self.read_at(buf, offset) })
    }

    /// Asynchronous counterpart of [`Self::write_at`].
    fn write_at_async<'a>(&'a self, buf: &'a [u8], offset: u64) -> crate::VfsFuture<'a, usize> {
        alloc::boxed::Box::pin(async move { self.write_at(buf, offset) })
    }

    /// Asynchronous counterpart of [`Self::append`].
    fn append_async<'a>(&'a self, buf: &'a [u8]) -> crate::VfsFuture<'a, (usize, u64)> {
        alloc::boxed::Box::pin(async move { self.append(buf) })
    }

    /// Synchronous settlement after a possibly cancelled resize. Backends
    /// with detached commits must wait for those commits before reading EOF.
    fn settle_layout(&self) -> VfsResult<u64> {
        self.len()
    }

    /// Waits for previously submitted layout changes, then returns the
    /// authoritative EOF. Include direct writes and range edits even when
    /// they do not change EOF. A dropped waiter does not cancel a commit.
    fn settle_layout_async(&self) -> crate::VfsFuture<'_, u64> {
        self.len_async()
    }

    /// Asynchronous counterpart of [`Self::set_len`].
    fn set_len_async(&self, len: u64) -> crate::VfsFuture<'_, ()> {
        alloc::boxed::Box::pin(async move { self.set_len(len) })
    }
}

/// Shared handle to a regular file's backend operations.
#[derive(Clone)]
#[repr(transparent)]
pub struct FileNode(Arc<dyn RegularFileOps>);

impl Deref for FileNode {
    type Target = dyn RegularFileOps;

    fn deref(&self) -> &Self::Target {
        &*self.0
    }
}

impl From<FileNode> for Arc<dyn NodeOps> {
    fn from(node: FileNode) -> Self {
        node.0.clone()
    }
}

impl FileNode {
    /// Wraps the supplied regular-file operations in a cloneable node handle.
    pub fn new(ops: Arc<dyn RegularFileOps>) -> Self {
        Self(ops)
    }

    /// Returns the underlying reference-counted operations object.
    pub fn inner(&self) -> &Arc<dyn RegularFileOps> {
        &self.0
    }

    /// Downcasts the operations to a concrete backend type.
    ///
    /// Returns [`VfsError::InvalidInput`] when the node is not an instance of `T`.
    pub fn downcast<T: RegularFileOps>(self: &Arc<Self>) -> VfsResult<Arc<T>> {
        self.0
            .clone()
            .into_any()
            .downcast()
            .map_err(|_| VfsError::InvalidInput)
    }
}
