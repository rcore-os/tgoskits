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
    Allocate(PreallocationMode),
    PunchHole,
    ZeroRange(PreallocationMode),
    CollapseRange,
    InsertRange,
}

/// Allocation state of one file-to-device extent mapping.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileExtentState {
    Initialized,
    Unwritten,
    Inline,
}

/// Mapping namespace selected for a file extent query.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileExtentTarget {
    Data,
    ExtendedAttributes,
}

/// One byte-addressed extent mapping returned by a filesystem backend.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileExtent {
    pub logical_start: u64,
    pub physical_start: u64,
    pub length: u64,
    pub state: FileExtentState,
    pub merged: bool,
}

/// Bounded result of a file extent query.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileExtentMap {
    pub extents: alloc::vec::Vec<FileExtent>,
    pub mapped_extents: usize,
    pub complete: bool,
}

pub trait RegularFileOps: NodeOps {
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

    /// Reads backing storage for page-cache population without updating `atime`.
    fn read_without_atime(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        self.read_at(buf, offset)
    }

    /// Writes a number of bytes starting from a given offset.
    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize>;

    /// Writes a number of bytes starting from a given offset while preserving
    /// set-id (`S_ISUID` / executable `S_ISGID`) bits (used for `CAP_FSETID`).
    fn write_at_preserving_privs(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        self.write_at(buf, offset)
    }

    /// Writes dirty page-cache contents to backing storage without updating
    /// logical write timestamps (`mtime`/`ctime`).
    ///
    /// Every cacheable non-resident backend must override this method so
    /// page-cache writeback cannot clobber explicit timestamps (for example
    /// those set by `futimens`).
    fn write_without_timestamps(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::OperationNotSupported)
    }

    /// Appends data to the file.
    ///
    /// Returns `(written, offset)` where `written` is the number of bytes
    /// written and `offset` is the new file size.
    fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)>;

    /// Appends data to the file while preserving set-id (`S_ISUID` / executable
    /// `S_ISGID`) bits (used for `CAP_FSETID`).
    fn append_preserving_privs(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
        self.append(buf)
    }

    /// Sets the size of the file.
    fn set_len(&self, len: u64) -> VfsResult<()>;

    /// Sets the size of the file while preserving set-id (`S_ISUID` / executable
    /// `S_ISGID`) bits (used for `CAP_FSETID`).
    fn set_len_preserving_privs(&self, len: u64) -> VfsResult<()> {
        self.set_len(len)
    }

    /// Validates whether this backend supports `operation` on
    /// `[offset, offset + len)` without mutating state.
    ///
    /// Callers run this read-only preflight before clearing set-id bits or
    /// updating timestamps so unsupported or invalid range operations fail
    /// without metadata side effects.
    fn validate_range_operation(
        &self,
        _offset: u64,
        _len: u64,
        _operation: FileRangeOperation,
    ) -> VfsResult<()> {
        Err(VfsError::OperationNotSupported)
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

    /// Applies one storage or mapping operation to a byte range while
    /// preserving set-id (`S_ISUID` / executable `S_ISGID`) bits (used for
    /// `CAP_FSETID`).
    fn operate_range_preserving_privs(
        &self,
        offset: u64,
        len: u64,
        operation: FileRangeOperation,
    ) -> VfsResult<()> {
        self.operate_range(offset, len, operation)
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
    pub fn new(ops: Arc<dyn RegularFileOps>) -> Self {
        Self(ops)
    }

    pub fn inner(&self) -> &Arc<dyn RegularFileOps> {
        &self.0
    }

    pub fn downcast<T: RegularFileOps>(self: &Arc<Self>) -> VfsResult<Arc<T>> {
        self.0
            .clone()
            .into_any()
            .downcast()
            .map_err(|_| VfsError::InvalidInput)
    }
}
