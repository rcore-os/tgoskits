//! Positioned data I/O and page-cache integration.
use alloc::sync::Arc;
use core::io::BorrowedCursor;

use ax_io::prelude::*;
use axfs_ng_vfs::{
    FileExtentMap, FileExtentTarget, FileNode, FileRangeOperation, Location, NodeFlags, NodeType,
    PreallocationMode, RegularFileOps, VfsError, VfsResult, WritebackPolicy,
};

use crate::{file::cache::CachedFile, io_error_to_vfs_error, vfs_error_to_io_error};

/// Bounds the kernel copy of one write to a packet node.
pub const MAX_PACKET_RECORD: usize = 1 << 17;

/// I/O selected when an operating system opens a special inode.
pub trait OpenedFileIo: Send + Sync {
    /// Captures an already established immutable data binding.
    ///
    /// Never return an endpoint that may acquire or switch its backing later.
    /// Retain this open's actual lifetime lease in the returned handle; default
    /// providers cannot certify this contract. Preparation may take a binding
    /// lock, but subsequent handle I/O must not enter it or resolve paths.
    fn prepare_data(self: Arc<Self>) -> VfsResult<super::FileDataHandle> {
        Err(VfsError::OperationNotSupported)
    }

    /// Returns the current logical length of the file in bytes.
    fn len(&self) -> VfsResult<u64>;
    /// Returns whether the current logical length is zero.
    fn is_empty(&self) -> VfsResult<bool> {
        self.len().map(|len| len == 0)
    }
    /// Returns node behavior flags that affect how I/O is dispatched.
    fn flags(&self) -> NodeFlags;
    /// Reads up to `buf.len()` bytes starting at byte `offset`.
    ///
    /// Returns the number of bytes read, which may be less than requested.
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize>;
    /// Writes up to `buf.len()` bytes starting at byte `offset`.
    ///
    /// Returns the number of bytes written, which may be less than requested.
    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize>;
    /// Returns whether this opened handle supports [`Self::append`] without
    /// mutating state.
    fn supports_append(&self) -> bool {
        false
    }
    /// Appends `buf` at the current end of the file.
    ///
    /// Returns the number of bytes written and the resulting end offset.
    /// Providers without append support report [`VfsError::InvalidInput`].
    fn append(&self, _buf: &[u8]) -> VfsResult<(usize, u64)> {
        Err(VfsError::InvalidInput)
    }
    /// Returns whether this opened handle supports [`Self::set_len`] without
    /// mutating state.
    fn supports_set_len(&self) -> bool {
        false
    }
    /// Validates whether this opened handle allows changing the file size to
    /// `len` without mutating state.
    fn validate_set_len(&self, _len: u64) -> VfsResult<()> {
        Ok(())
    }
    /// Truncates or extends the file to `len` bytes.
    fn set_len(&self, _len: u64) -> VfsResult<()> {
        Err(VfsError::InvalidInput)
    }
    /// Flushes cached data, and metadata when `data_only` is false, to storage.
    fn sync(&self, data_only: bool) -> VfsResult<()>;
}

impl OpenedFileIo for Location {
    fn len(&self) -> VfsResult<u64> {
        Location::len(self)
    }

    fn flags(&self) -> NodeFlags {
        Location::flags(self)
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        self.entry().as_file()?.read_at(buf, offset)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        self.entry().as_file()?.write_at(buf, offset)
    }

    fn sync(&self, data_only: bool) -> VfsResult<()> {
        self.entry().as_file()?.sync(data_only)
    }
}

impl OpenedFileIo for FileNode {
    fn len(&self) -> VfsResult<u64> {
        self.inner().len()
    }

    fn flags(&self) -> NodeFlags {
        self.inner().flags()
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        self.inner().read_at(buf, offset)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        self.inner().write_at(buf, offset)
    }

    fn supports_append(&self) -> bool {
        true
    }

    fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
        self.inner().append(buf)
    }

    fn supports_set_len(&self) -> bool {
        true
    }

    fn validate_set_len(&self, len: u64) -> VfsResult<()> {
        self.inner().validate_set_len(len)
    }

    fn set_len(&self, len: u64) -> VfsResult<()> {
        self.inner().set_len(len)
    }

    fn sync(&self, data_only: bool) -> VfsResult<()> {
        self.inner().sync(data_only)
    }
}

/// Low-level interface for file operations.
#[derive(Clone)]
pub enum FileBackend {
    /// File I/O goes through the page cache.
    Cached(CachedFile),
    /// File I/O bypasses the page cache and hits the VFS directly.
    Direct(Location),
    /// Regular-file operations owned by this open; metadata uses the location.
    OpenedRegular {
        /// Location used for metadata and permission checks.
        location: Location,
        /// Per-open regular-file operations created by the open hook.
        operations: FileNode,
    },
    /// The opened handle has independent I/O, and the location supplies metadata.
    Opened {
        /// Location used for metadata and permission checks.
        location: Location,
        /// Positioned I/O implementation selected for this open handle.
        io: Arc<dyn OpenedFileIo>,
    },
}

impl FileBackend {
    pub(crate) fn new_direct(location: Location) -> Self {
        Self::Direct(location)
    }

    pub(crate) fn new_cached(location: Location) -> VfsResult<Self> {
        Ok(Self::Cached(CachedFile::get_or_create(location)?))
    }

    /// Returns flags from the active I/O provider.
    pub(super) fn flags(&self) -> NodeFlags {
        match self {
            Self::OpenedRegular { operations, .. } => operations.inner().flags(),
            Self::Opened { io, .. } => io.flags(),
            Self::Cached(_) | Self::Direct(_) => self.location().flags(),
        }
    }

    fn regular_operations(&self) -> VfsResult<&FileNode> {
        match self {
            Self::OpenedRegular { operations, .. } => Ok(operations),
            _ => self.location().entry().as_file(),
        }
    }

    /// Returns the backend-visible file length.
    pub fn len(&self) -> VfsResult<u64> {
        match self {
            Self::Cached(cached) => Ok(cached.len()),
            Self::Direct(loc) => loc.len(),
            Self::OpenedRegular { operations, .. } => operations.inner().len(),
            Self::Opened { io, .. } => io.len(),
        }
    }

    /// Returns whether the backend-visible file length is zero.
    pub fn is_empty(&self) -> VfsResult<bool> {
        self.len().map(|len| len == 0)
    }

    /// Reads data from the file at `offset` into `dst`.
    pub fn read_at(&self, dst: impl Write + IoBufMut, offset: u64) -> VfsResult<usize> {
        match self {
            Self::Cached(cached) => cached.read_at(dst, offset),
            Self::Direct(location) => Self::read_direct(location, dst, offset),
            Self::OpenedRegular { operations, .. } => Self::read_direct(operations, dst, offset),
            Self::Opened { io, .. } => Self::read_direct(io.as_ref(), dst, offset),
        }
    }

    fn read_direct(
        io: &dyn OpenedFileIo,
        mut dst: impl Write + IoBufMut,
        mut offset: u64,
    ) -> VfsResult<usize> {
        let packet = io.flags().contains(NodeFlags::PACKET);
        let mut total = 0;
        while !dst.is_full() {
            let read = match dst
                .read_from(&mut ax_io::read_fn(|buf| {
                    io.read_at(buf, offset)
                        .map_err(vfs_error_to_io_error)
                        .inspect(|read| {
                            offset += *read as u64;
                        })
                }))
                .map_err(io_error_to_vfs_error)
            {
                Ok(read) => read,
                // Completed reads may already have consumed device data.
                // Report that progress before any later read/copy error.
                Err(_) if total > 0 => break,
                Err(err) => return Err(err),
            };
            if read == 0 {
                break;
            }
            total += read;
            if packet {
                break;
            }
        }
        Ok(total)
    }

    /// Reads directly into exclusively borrowed, resident kernel storage.
    ///
    /// Unlike an arbitrary Writer, this destination cannot fault or reenter
    /// the cache during a copy. Cached reads need no intermediate page.
    /// Direct backends retain their existing initialization and I/O contract.
    /// Returns only this call's byte count; an error may leave a filled prefix.
    pub fn read_buf_at(&self, dst: BorrowedCursor<'_, u8>, offset: u64) -> VfsResult<usize> {
        match self {
            Self::Cached(cached) => cached.read_buf_at(dst, offset),
            Self::Direct(_) | Self::OpenedRegular { .. } | Self::Opened { .. } => {
                self.read_at(dst, offset)
            }
        }
    }

    /// Writes `src` to the file at `offset`.
    pub fn write_at(&self, src: impl Read + IoBuf, offset: u64) -> VfsResult<usize> {
        self.write_at_with_prepare_and_privs(src, offset, false, || Ok(()))
    }

    /// Writes `src` to the file at `offset` while preserving set-id bits.
    pub fn write_at_preserving_privs(
        &self,
        src: impl Read + IoBuf,
        offset: u64,
    ) -> VfsResult<usize> {
        self.write_at_with_prepare_and_privs(src, offset, true, || Ok(()))
    }

    /// Writes `src` to the file at `offset`, running `prepare` before mutating
    /// data and inside the single cached-write admission guard for cached files.
    pub(crate) fn write_at_with_prepare_and_privs(
        &self,
        src: impl Read + IoBuf,
        offset: u64,
        preserve_privs: bool,
        prepare: impl FnOnce() -> VfsResult<()>,
    ) -> VfsResult<usize> {
        match self {
            Self::Cached(cached) => cached.write_at_with_hooks_and_privs(
                src,
                offset,
                preserve_privs,
                prepare,
                |written| Self::finish_cached_write(cached, written),
            ),
            Self::Direct(_) | Self::OpenedRegular { .. } => {
                let operations = self.regular_operations()?;
                let ops = operations.inner().as_ref();
                if ops.flags().contains(NodeFlags::PACKET) {
                    let record = Self::stage_record(src)?;
                    prepare()?;
                    return if preserve_privs {
                        RegularFileOps::write_at_preserving_privs(ops, &record, offset)
                    } else {
                        RegularFileOps::write_at(ops, &record, offset)
                    };
                }
                prepare()?;
                Self::write_direct_with(src, offset, |buf, pos| {
                    if preserve_privs {
                        RegularFileOps::write_at_preserving_privs(ops, buf, pos)
                    } else {
                        RegularFileOps::write_at(ops, buf, pos)
                    }
                })
            }
            Self::Opened { io, .. } => {
                if io.flags().contains(NodeFlags::PACKET) {
                    let record = Self::stage_record(src)?;
                    prepare()?;
                    return io.write_at(&record, offset);
                }
                prepare()?;
                Self::write_direct_with(src, offset, |buf, pos| io.write_at(buf, pos))
            }
        }
    }

    fn write_direct_with(
        mut src: impl Read + IoBuf,
        mut offset: u64,
        mut write_at: impl FnMut(&[u8], u64) -> VfsResult<usize>,
    ) -> VfsResult<usize> {
        let mut total = 0;
        let mut buf = [0; ax_io::DEFAULT_BUF_SIZE];
        while !src.is_empty() {
            let limit = src.remaining().min(buf.len());
            let read = src.read(&mut buf[..limit]).map_err(io_error_to_vfs_error)?;
            if read == 0 {
                break;
            }
            let mut chunk_written = 0;
            while chunk_written < read {
                let written = match write_at(&buf[chunk_written..read], offset) {
                    Ok(written) => written,
                    Err(VfsError::WouldBlock) if total > 0 => return Ok(total),
                    Err(err) => return Err(err),
                };
                if written == 0 {
                    return Ok(total);
                }
                offset += written as u64;
                total += written;
                chunk_written += written;
            }
        }
        Ok(total)
    }

    /// Copies an entire record before its backend can change any state.
    fn stage_record(mut src: impl Read + IoBuf) -> VfsResult<alloc::vec::Vec<u8>> {
        let len = src.remaining();
        if len > MAX_PACKET_RECORD {
            return Err(VfsError::InvalidInput);
        }
        let mut record = alloc::vec![0; len];
        src.read_exact(&mut record).map_err(io_error_to_vfs_error)?;
        Ok(record)
    }

    /// Appends `src` to the end of the file. Returns `(bytes_written, new_end)`.
    pub fn append(&self, src: impl Read + IoBuf) -> VfsResult<(usize, u64)> {
        self.append_with_prepare_and_privs(src, false, || Ok(()))
    }

    /// Appends `src` to the end of the file while preserving set-id bits.
    pub fn append_preserving_privs(&self, src: impl Read + IoBuf) -> VfsResult<(usize, u64)> {
        self.append_with_prepare_and_privs(src, true, || Ok(()))
    }

    /// Appends `src` to the end of the file, running `prepare` before mutating
    /// data and inside the single cached-write admission guard for cached files.
    pub(crate) fn append_with_prepare_and_privs(
        &self,
        src: impl Read + IoBuf,
        preserve_privs: bool,
        prepare: impl FnOnce() -> VfsResult<()>,
    ) -> VfsResult<(usize, u64)> {
        match self {
            Self::Cached(cached) => {
                cached.append_with_hooks_and_privs(src, preserve_privs, prepare, |written| {
                    Self::finish_cached_write(cached, written)
                })
            }
            Self::Opened { io, .. } => {
                if !io.supports_append() {
                    return Err(VfsError::InvalidInput);
                }
                if io.flags().contains(NodeFlags::PACKET) {
                    let record = Self::stage_record(src)?;
                    prepare()?;
                    return io.append(&record);
                }
                prepare()?;
                Self::append_direct(io.as_ref(), src, |buf| io.append(buf))
            }
            Self::Direct(_) | Self::OpenedRegular { .. } => {
                let operations = self.regular_operations()?;
                let ops = operations.inner().as_ref();
                if ops.flags().contains(NodeFlags::PACKET) {
                    let record = Self::stage_record(src)?;
                    prepare()?;
                    return if preserve_privs {
                        RegularFileOps::append_preserving_privs(ops, &record)
                    } else {
                        RegularFileOps::append(ops, &record)
                    };
                }
                prepare()?;
                Self::append_staged(
                    src,
                    || ops.len(),
                    |buf| {
                        if preserve_privs {
                            RegularFileOps::append_preserving_privs(ops, buf)
                        } else {
                            RegularFileOps::append(ops, buf)
                        }
                    },
                )
            }
        }
    }

    /// Appends `src` through an opened I/O provider.
    fn append_direct(
        io: &dyn OpenedFileIo,
        src: impl Read + IoBuf,
        append: impl FnMut(&[u8]) -> VfsResult<(usize, u64)>,
    ) -> VfsResult<(usize, u64)> {
        Self::append_staged(src, || io.len(), append)
    }

    /// Appends `src` through `append`.
    ///
    /// `end` reports the file length before the first append, and `append`
    /// performs one append step. The returned end offset is the one reported
    /// by the last successful append.
    fn append_staged(
        mut src: impl Read + IoBuf,
        end: impl FnOnce() -> VfsResult<u64>,
        mut append: impl FnMut(&[u8]) -> VfsResult<(usize, u64)>,
    ) -> VfsResult<(usize, u64)> {
        let mut total = 0;
        let mut end = end()?;
        while src.remaining() > 0 {
            let mut offered = 0;
            let written = match src
                .write_to(&mut ax_io::write_fn(|buf| {
                    offered = buf.len();
                    append(buf)
                        .map_err(vfs_error_to_io_error)
                        .map(|(n, offset)| {
                            end = offset;
                            n
                        })
                }))
                .map_err(io_error_to_vfs_error)
            {
                Ok(written) => written,
                Err(VfsError::WouldBlock) if total > 0 => break,
                Err(err) => return Err(err),
            };
            total += written;
            if written == 0 || written < offered {
                break;
            }
        }
        Ok((total, end))
    }

    fn finish_cached_write(cached: &CachedFile, written: usize) -> VfsResult<()> {
        if written != 0
            && matches!(
                cached.location().node_type(),
                NodeType::RegularFile | NodeType::BlockDevice
            )
            && cached
                .location()
                .entry()
                .writeback_policy()?
                .contains(WritebackPolicy::SYNCHRONOUS)
        {
            // Complete dirty cache pages before a write to a synchronous inode
            // is reported successful, including writes from file-backed block I/O.
            cached.sync(false)?;
        }
        Ok(())
    }

    /// Returns a reference to the underlying [`Location`].
    pub fn location(&self) -> &Location {
        match self {
            Self::Cached(cached) => cached.location(),
            Self::Direct(loc) => loc,
            Self::OpenedRegular { location, .. } => location,
            Self::Opened { location, .. } => location,
        }
    }

    /// Flushes cached data (and optionally metadata) to disk.
    pub fn sync(&self, data_only: bool) -> VfsResult<()> {
        match self {
            Self::Cached(cached) => cached.sync(data_only),
            Self::Direct(loc) => loc.entry().as_file()?.sync(data_only),
            Self::OpenedRegular { operations, .. } => operations.inner().sync(data_only),
            Self::Opened { io, .. } => io.sync(data_only),
        }
    }

    /// Truncates or extends the file to `len` bytes.
    pub fn set_len(&self, len: u64) -> VfsResult<()> {
        self.set_len_with_prepare_and_privs(len, false, || Ok(()))
    }

    /// Truncates or extends the file to `len` bytes while preserving set-id bits.
    pub fn set_len_preserving_privs(&self, len: u64) -> VfsResult<()> {
        self.set_len_with_prepare_and_privs(len, true, || Ok(()))
    }

    /// Truncates or extends the file to `len` bytes, running `prepare` before
    /// mutating state and inside the single cached-write admission guard for
    /// cached files.
    pub(crate) fn set_len_with_prepare_and_privs(
        &self,
        len: u64,
        preserve_privs: bool,
        prepare: impl FnOnce() -> VfsResult<()>,
    ) -> VfsResult<()> {
        match self {
            Self::Cached(cached) => {
                cached.set_len_with_prepare_and_privs(len, preserve_privs, prepare)
            }
            Self::Direct(_) | Self::OpenedRegular { .. } => {
                let operations = self.regular_operations()?;
                let ops = operations.inner().as_ref();
                ops.validate_set_len(len)?;
                prepare()?;
                if preserve_privs {
                    RegularFileOps::set_len_preserving_privs(ops, len)
                } else {
                    RegularFileOps::set_len(ops, len)
                }
            }
            Self::Opened { io, .. } => {
                if !io.supports_set_len() {
                    return Err(VfsError::InvalidInput);
                }
                io.validate_set_len(len)?;
                prepare()?;
                io.set_len(len)
            }
        }
    }

    /// Reserves backing storage for a byte range.
    pub fn preallocate(&self, offset: u64, len: u64, mode: PreallocationMode) -> VfsResult<()> {
        self.operate_range(offset, len, FileRangeOperation::Allocate(mode))
    }

    /// Applies a storage or mapping operation to a byte range.
    pub fn operate_range(
        &self,
        offset: u64,
        len: u64,
        operation: FileRangeOperation,
    ) -> VfsResult<()> {
        self.operate_range_with_prepare_and_privs(offset, len, operation, false, || Ok(()))
    }

    /// Applies a storage or mapping operation to a byte range while preserving
    /// set-id bits.
    pub fn operate_range_preserving_privs(
        &self,
        offset: u64,
        len: u64,
        operation: FileRangeOperation,
    ) -> VfsResult<()> {
        self.operate_range_with_prepare_and_privs(offset, len, operation, true, || Ok(()))
    }

    /// Applies a storage or mapping operation to a byte range, running `prepare`
    /// after read-only support and bounds validation and before mutating state.
    pub(crate) fn operate_range_with_prepare_and_privs(
        &self,
        offset: u64,
        len: u64,
        operation: FileRangeOperation,
        preserve_privs: bool,
        prepare: impl FnOnce() -> VfsResult<()>,
    ) -> VfsResult<()> {
        match self {
            Self::Cached(cached) => cached.operate_range_with_prepare_and_privs(
                offset,
                len,
                operation,
                preserve_privs,
                prepare,
            ),
            Self::Direct(_) | Self::OpenedRegular { .. } => {
                super::validate_range_operation(offset, len, operation, false)?;
                let operations = self.regular_operations()?;
                let ops = operations.inner().as_ref();
                ops.validate_range_operation(offset, len, operation)?;
                if matches!(
                    operation,
                    FileRangeOperation::CollapseRange | FileRangeOperation::InsertRange
                ) {
                    let observed_len = ops.len()?;
                    let end = offset.checked_add(len).ok_or(VfsError::FileTooLarge)?;
                    match operation {
                        FileRangeOperation::CollapseRange => {
                            if end >= observed_len {
                                return Err(VfsError::InvalidInput);
                            }
                        }
                        FileRangeOperation::InsertRange => {
                            if offset >= observed_len {
                                return Err(VfsError::InvalidInput);
                            }
                            observed_len
                                .checked_add(len)
                                .ok_or(VfsError::FileTooLarge)?;
                        }
                        _ => unreachable!(),
                    }
                }
                prepare()?;
                if preserve_privs {
                    ops.operate_range_preserving_privs(offset, len, operation)
                } else {
                    ops.operate_range(offset, len, operation)
                }
            }
            Self::Opened { .. } => Err(VfsError::OperationNotSupported),
        }
    }

    /// Queries the backing filesystem's allocated extent mappings.
    pub fn map_extents(
        &self,
        offset: u64,
        len: u64,
        target: FileExtentTarget,
        extent_limit: usize,
    ) -> VfsResult<FileExtentMap> {
        self.regular_operations()?
            .map_extents(offset, len, target, extent_limit)
    }
}
