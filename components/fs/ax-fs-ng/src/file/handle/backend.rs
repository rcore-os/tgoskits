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
    /// A regular file with direct data I/O and a shared cache owner for
    /// writeback, layout changes and synchronization with buffered aliases.
    DirectRegular(CachedFile),
    /// Uncached device, path or other provider without a shared data cache.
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

    #[cfg(test)]
    pub(crate) fn new_cached(location: Location) -> VfsResult<Self> {
        Ok(Self::Cached(CachedFile::get_or_create(location)?))
    }

    /// Returns flags from the active I/O provider.
    pub(super) fn flags(&self) -> NodeFlags {
        match self {
            Self::OpenedRegular { operations, .. } => operations.inner().flags(),
            Self::Opened { io, .. } => io.flags(),
            Self::Cached(_) | Self::DirectRegular(_) | Self::Direct(_) => self.location().flags(),
        }
    }

    fn regular_operations(&self) -> VfsResult<&FileNode> {
        match self {
            Self::OpenedRegular { operations, .. } => Ok(operations),
            _ => self.location().entry().as_file(),
        }
    }

    pub(super) fn buffered_times(&self) -> Option<&axfs_ng_vfs::BufferedFileTimes> {
        if matches!(self, Self::Opened { .. }) {
            return None;
        }
        self.regular_operations().ok()?.buffered_times()
    }

    /// Returns the backend-visible file length.
    pub fn len(&self) -> VfsResult<u64> {
        match self {
            Self::Cached(cached) | Self::DirectRegular(cached) => cached.settled_len(),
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
            Self::DirectRegular(cached) => Self::read_direct(&Bypass(cached), dst, offset),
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
            Self::DirectRegular(_)
            | Self::Direct(_)
            | Self::OpenedRegular { .. }
            | Self::Opened { .. } => self.read_at(dst, offset),
        }
    }

    /// Writes `src` to the file at `offset`.
    pub fn write_at(&self, src: impl Read + IoBuf, offset: u64) -> VfsResult<usize> {
        match self {
            Self::Cached(cached) => cached.write_at_with_completion(src, offset, |written| {
                Self::finish_cached_write(cached, written)
            }),
            Self::DirectRegular(cached) => Self::write_direct(&Bypass(cached), src, offset),
            Self::Direct(location) => Self::write_direct(location, src, offset),
            Self::OpenedRegular { operations, .. } => Self::write_direct(operations, src, offset),
            Self::Opened { io, .. } => Self::write_direct(io.as_ref(), src, offset),
        }
    }

    fn write_direct(
        io: &dyn OpenedFileIo,
        mut src: impl Read + IoBuf,
        mut offset: u64,
    ) -> VfsResult<usize> {
        if io.flags().contains(NodeFlags::PACKET) {
            let record = Self::stage_record(src)?;
            return io.write_at(&record, offset);
        }
        let mut total = 0;
        let mut buf = [0; ax_io::DEFAULT_BUF_SIZE];
        while !src.is_empty() {
            let limit = src.remaining().min(buf.len());
            let read = match src.read(&mut buf[..limit]) {
                Ok(read) => read,
                Err(_) if total != 0 => return Ok(total),
                Err(error) => return Err(io_error_to_vfs_error(error)),
            };
            if read == 0 {
                break;
            }
            let mut chunk_written = 0;
            while chunk_written < read {
                let written = match io.write_at(&buf[chunk_written..read], offset) {
                    Ok(written) => written,
                    Err(_) if total > 0 => return Ok(total),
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
        match self {
            Self::Cached(cached) => cached
                .append_with_completion(src, |written| Self::finish_cached_write(cached, written)),
            Self::DirectRegular(cache) => Self::append_staged(
                src,
                false,
                || cache.settled_len(),
                |buf| cache.write_direct(buf, None),
            ),
            Self::Opened { io, .. } => Self::append_direct(io.as_ref(), src, |buf| io.append(buf)),
            Self::Direct(_) | Self::OpenedRegular { .. } => {
                let operations = self.regular_operations()?;
                let ops = operations.inner().as_ref();
                Self::append_staged(
                    src,
                    ops.flags().contains(NodeFlags::PACKET),
                    || ops.len(),
                    |buf| RegularFileOps::append(ops, buf),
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
        Self::append_staged(
            src,
            io.flags().contains(NodeFlags::PACKET),
            || io.len(),
            append,
        )
    }

    /// Appends `src` through `append`, staging whole records for packet files.
    ///
    /// `packet` selects the record-staging rule, `end` reports the file length
    /// before the first append, and `append` performs one append step. The
    /// returned end offset is the one reported by the last successful append.
    fn append_staged(
        mut src: impl Read + IoBuf,
        packet: bool,
        end: impl FnOnce() -> VfsResult<u64>,
        mut append: impl FnMut(&[u8]) -> VfsResult<(usize, u64)>,
    ) -> VfsResult<(usize, u64)> {
        if packet {
            return append(&Self::stage_record(src)?);
        }
        let mut total = 0;
        let mut end = end()?;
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
                Err(_) if total > 0 => break,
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
            Self::Cached(cached) | Self::DirectRegular(cached) => cached.location(),
            Self::Direct(loc) => loc,
            Self::OpenedRegular { location, .. } => location,
            Self::Opened { location, .. } => location,
        }
    }

    /// Flushes cached data (and optionally metadata) to disk.
    pub fn sync(&self, data_only: bool) -> VfsResult<()> {
        match self {
            Self::Cached(cached) | Self::DirectRegular(cached) => cached.sync(data_only),
            Self::Direct(loc) => loc.entry().as_file()?.sync(data_only),
            Self::OpenedRegular { operations, .. } => operations.inner().sync(data_only),
            Self::Opened { io, .. } => io.sync(data_only),
        }
    }

    /// Truncates or extends the file to `len` bytes.
    pub fn set_len(&self, len: u64) -> VfsResult<()> {
        match self {
            Self::Cached(cached) | Self::DirectRegular(cached) => cached.set_len(len),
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
            Self::Cached(cached) | Self::DirectRegular(cached) => {
                cached.operate_range(offset, len, operation)
            }
            Self::Direct(loc) => loc.entry().as_file()?.operate_range(offset, len, operation),
            Self::OpenedRegular { operations, .. } => {
                operations.operate_range(offset, len, operation)
            }
            Self::Opened { .. } => Err(VfsError::OperationNotSupported),
        }
    }

    /// Reserves backing storage asynchronously.
    pub async fn preallocate_async(
        &self,
        offset: u64,
        len: u64,
        mode: PreallocationMode,
    ) -> VfsResult<()> {
        self.operate_range_async(offset, len, FileRangeOperation::Allocate(mode))
            .await
    }

    /// Applies a range operation through the selected asynchronous backend.
    pub async fn operate_range_async(
        &self,
        offset: u64,
        len: u64,
        operation: FileRangeOperation,
    ) -> VfsResult<()> {
        match self {
            Self::Cached(cache) | Self::DirectRegular(cache) => {
                cache.operate_range_async(offset, len, operation).await
            }
            Self::Opened { .. } => Err(VfsError::OperationNotSupported),
            Self::Direct(_) | Self::OpenedRegular { .. } => {
                self.regular_operations()?
                    .inner()
                    .operate_range_async(offset, len, operation)
                    .await
            }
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

impl FileBackend {
    /// Asynchronous read at using this description's selected backend.
    pub async fn read_at_async(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        match self {
            Self::Cached(cache) => cache.read_at_async(buf, offset).await,
            Self::DirectRegular(cache) => cache.read_direct_async(buf, offset).await,
            Self::Opened { .. } => self.read_at(buf, offset),
            Self::Direct(_) | Self::OpenedRegular { .. } => {
                self.regular_operations()?
                    .inner()
                    .read_at_async(buf, offset)
                    .await
            }
        }
    }

    /// Asynchronous write at using this description's selected backend.
    pub async fn write_at_async(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        match self {
            Self::Cached(cache) => cache.write_at_async(buf, offset).await,
            Self::DirectRegular(cache) => cache
                .write_direct_async(buf, Some(offset))
                .await
                .map(|(n, _)| n),
            Self::Opened { .. } => self.write_at(buf, offset),
            Self::Direct(_) | Self::OpenedRegular { .. } => {
                self.regular_operations()?
                    .inner()
                    .write_at_async(buf, offset)
                    .await
            }
        }
    }

    /// Asynchronous append using this description's selected backend.
    pub async fn append_async(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
        match self {
            Self::Cached(cache) => cache.append_async(buf).await,
            Self::DirectRegular(cache) => cache.write_direct_async(buf, None).await,
            Self::Opened { .. } => self.append(buf),
            Self::Direct(_) | Self::OpenedRegular { .. } => {
                self.regular_operations()?.inner().append_async(buf).await
            }
        }
    }

    /// Asynchronous set len using this description's selected backend.
    pub async fn set_len_async(&self, len: u64) -> VfsResult<()> {
        match self {
            Self::Cached(cache) | Self::DirectRegular(cache) => cache.set_len_async(len).await,
            Self::Opened { .. } => self.set_len(len),
            Self::Direct(_) | Self::OpenedRegular { .. } => {
                self.regular_operations()?.inner().set_len_async(len).await
            }
        }
    }

    /// Asynchronous sync using this description's selected backend.
    pub async fn sync_async(&self, data_only: bool) -> VfsResult<()> {
        match self {
            Self::Cached(cache) | Self::DirectRegular(cache) => cache.sync_async(data_only).await,
            Self::Opened { .. } => self.sync(data_only),
            Self::Direct(_) | Self::OpenedRegular { .. } => {
                self.regular_operations()?
                    .inner()
                    .sync_async(data_only)
                    .await
            }
        }
    }
}

// Keep user copies outside cache admission. Each invocation owns only a
// resident kernel slice, even when the caller uses a faulting reader/writer.
struct Bypass<'a>(&'a CachedFile);

impl OpenedFileIo for Bypass<'_> {
    fn len(&self) -> VfsResult<u64> {
        self.0.settled_len()
    }

    fn flags(&self) -> NodeFlags {
        self.0.location().flags()
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        self.0.read_direct(buf, offset)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        self.0.write_direct(buf, Some(offset)).map(|(n, _)| n)
    }

    fn sync(&self, data_only: bool) -> VfsResult<()> {
        self.0.sync(data_only)
    }
}
