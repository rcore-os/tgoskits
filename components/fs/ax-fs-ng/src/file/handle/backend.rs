//! Positioned data I/O and page-cache integration.
use alloc::sync::Arc;
use core::io::BorrowedCursor;

use ax_io::prelude::*;
use axfs_ng_vfs::{
    AccessPolicy, AllowAllPolicy, FileExtentMap, FileExtentTarget, FileNode, FileRangeOperation,
    Location, NodeFlags, NodeType, PreallocationMode, RegularFileOps, VfsError, VfsResult,
    WritebackPolicy,
};

use super::apply_file_modified_metadata;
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
    /// Appends `buf` at the current end of the file.
    ///
    /// Returns the number of bytes written and the resulting end offset.
    /// Providers without append support report [`VfsError::InvalidInput`].
    fn append(&self, _buf: &[u8]) -> VfsResult<(usize, u64)> {
        Err(VfsError::InvalidInput)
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

    fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
        self.inner().append(buf)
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
        let read_once = io
            .flags()
            .intersects(NodeFlags::PACKET | NodeFlags::READ_ONCE);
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
            if read_once {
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
        self.write_at_with_policy(src, offset, &AllowAllPolicy)
    }

    /// Like [`Self::write_at`] with the caller's content modification policy.
    pub fn write_at_with_policy(
        &self,
        src: impl Read + IoBuf,
        offset: u64,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<usize> {
        self.write_at_inner(src, offset, || {
            apply_file_modified_metadata(self.location(), policy)
        })
    }

    /// Storage I/O for layered files whose outer inode owns logical metadata.
    pub fn write_storage_at(&self, src: impl Read + IoBuf, offset: u64) -> VfsResult<usize> {
        self.write_at_inner(src, offset, || Ok(()))
    }

    fn write_at_inner(
        &self,
        src: impl Read + IoBuf,
        offset: u64,
        modified: impl Fn() -> VfsResult<()>,
    ) -> VfsResult<usize> {
        let io: &dyn OpenedFileIo = match self {
            Self::Cached(cached) => {
                return cached
                    .write_with_completion(src, Some(offset), modified, |written| {
                        Self::finish_cached_write(cached, written)
                    })
                    .map(|(n, _)| n);
            }
            Self::Direct(location) => location,
            Self::OpenedRegular { operations, .. } => operations,
            Self::Opened { io, .. } => io.as_ref(),
        };
        let mut src = src;
        let mut offset = offset;
        if io.flags().contains(NodeFlags::PACKET) {
            let record = Self::stage_record(src)?;
            let written = io.write_at(&record, offset)?;
            if written != 0 {
                modified()?;
            }
            return Ok(written);
        }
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
                let written = match io.write_at(&buf[chunk_written..read], offset) {
                    Ok(written) => written,
                    Err(VfsError::WouldBlock) if total > 0 => return Ok(total),
                    Err(err) => return Err(err),
                };
                if written == 0 {
                    return Ok(total);
                }
                if total == 0 {
                    modified()?;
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
        self.append_with_policy(src, &AllowAllPolicy)
    }

    /// Like [`Self::append`] with the caller's content modification policy.
    pub(super) fn append_with_policy(
        &self,
        src: impl Read + IoBuf,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<(usize, u64)> {
        self.append_inner(src, || {
            apply_file_modified_metadata(self.location(), policy)
        })
    }

    /// Storage I/O for layered files whose outer inode owns logical metadata.
    pub fn append_storage(&self, src: impl Read + IoBuf) -> VfsResult<(usize, u64)> {
        self.append_inner(src, || Ok(()))
    }

    fn append_inner(
        &self,
        src: impl Read + IoBuf,
        modified: impl Fn() -> VfsResult<()>,
    ) -> VfsResult<(usize, u64)> {
        let io: &dyn OpenedFileIo = match self {
            Self::Cached(cached) => {
                return cached.write_with_completion(src, None, modified, |written| {
                    Self::finish_cached_write(cached, written)
                });
            }
            Self::Opened { io, .. } => io.as_ref(),
            Self::Direct(_) | Self::OpenedRegular { .. } => self.regular_operations()?,
        };
        let mut appended = false;
        let mut append = |buf: &[u8]| {
            let result = io.append(buf)?;
            if !appended && result.0 != 0 {
                modified()?;
                appended = true;
            }
            Ok(result)
        };
        if io.flags().contains(NodeFlags::PACKET) {
            return append(&Self::stage_record(src)?);
        }
        let mut src = src;
        let mut total = 0;
        let mut end = io.len()?;
        while src.remaining() > 0 {
            let chunk = src.remaining().min(ax_io::DEFAULT_BUF_SIZE);
            let written = match src
                .write_to(&mut ax_io::write_fn(|buf| {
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
            if written == 0 || written < chunk {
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
        self.set_len_with_policy(len, &AllowAllPolicy)
    }

    /// Resizes with the caller's content modification policy.
    pub fn set_len_with_policy(&self, len: u64, policy: &dyn AccessPolicy) -> VfsResult<()> {
        if let Self::Cached(cached) = self {
            return cached.set_len_with_policy(len, policy);
        }
        self.set_len_storage(len)?;
        apply_file_modified_metadata(self.location(), policy)
    }

    /// Resizes storage for a layered file whose outer inode owns metadata.
    pub fn set_len_storage(&self, len: u64) -> VfsResult<()> {
        match self {
            Self::Cached(cached) => crate::file::CacheIo::set_len(cached, len),
            Self::Direct(loc) => loc.entry().as_file()?.set_len(len),
            Self::OpenedRegular { operations, .. } => {
                RegularFileOps::set_len(operations.inner().as_ref(), len)
            }
            Self::Opened { io, .. } => io.set_len(len),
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
        match self {
            Self::Cached(cached) => cached.operate_range(offset, len, operation),
            Self::Direct(loc) => loc.entry().as_file()?.operate_range(offset, len, operation),
            Self::OpenedRegular { operations, .. } => {
                operations.operate_range(offset, len, operation)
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
