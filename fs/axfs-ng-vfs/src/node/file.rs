use alloc::sync::Arc;
use core::ops::Deref;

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
    /// Reserve backing storage.
    Allocate(PreallocationMode),
    /// Deallocate the range while preserving zero reads.
    PunchHole,
    /// Zero the range.
    ZeroRange(PreallocationMode),
    /// Remove the range and shift following data left.
    CollapseRange,
    /// Insert a hole and shift following data right.
    InsertRange,
}

/// Allocation state of one file-to-device extent mapping.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileExtentState {
    /// Initialized file data.
    Initialized,
    /// Preallocated data that reads as zero.
    Unwritten,
    /// Data stored inline in the inode.
    Inline,
}

/// Mapping namespace selected for a file extent query.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileExtentTarget {
    /// File data mappings.
    Data,
    /// Extended attribute mappings.
    ExtendedAttributes,
}

/// One byte-addressed extent mapping returned by a filesystem backend.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileExtent {
    /// Logical byte offset.
    pub logical_start: u64,
    /// Physical byte offset.
    pub physical_start: u64,
    /// Extent length in bytes.
    pub length: u64,
    /// Allocation state.
    pub state: FileExtentState,
    /// Whether adjacent mappings were merged.
    pub merged: bool,
}

/// Bounded result of a file extent query.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileExtentMap {
    /// Materialized extent records.
    pub extents: alloc::vec::Vec<FileExtent>,
    /// Total mappings reported by the query.
    pub mapped_extents: usize,
    /// Whether the requested range was fully traversed.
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

/// Byte-addressed regular-file operations implemented by filesystem backends.
pub trait RegularFileOps: NodeOps {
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

    /// Writes a number of bytes starting from a given offset.
    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize>;

    /// Appends data to the file.
    ///
    /// Returns `(written, offset)` where `written` is the number of bytes
    /// written and `offset` is the new file size.
    fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)>;

    /// Sets the size of the file.
    fn set_len(&self, len: u64) -> VfsResult<()>;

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
    /// Wraps regular-file operations in a cloneable node handle.
    pub fn new(ops: Arc<dyn RegularFileOps>) -> Self {
        Self(ops)
    }

    /// Returns the underlying regular-file operation object.
    pub fn inner(&self) -> &Arc<dyn RegularFileOps> {
        &self.0
    }

    /// Downcasts the operation object to a concrete provider type.
    pub fn downcast<T: RegularFileOps>(self: &Arc<Self>) -> VfsResult<Arc<T>> {
        self.0
            .clone()
            .into_any()
            .downcast()
            .map_err(|_| VfsError::InvalidInput)
    }
}
