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

/// Returns whether `flags` select a byte-stream node eligible for
/// single-attempt staged stream writes (`STREAM` and neither `PACKET` nor
/// `BLOCKING`).
pub const fn is_staged_stream_flags(flags: NodeFlags) -> bool {
    flags.contains(NodeFlags::STREAM)
        && !flags.intersects(NodeFlags::PACKET.union(NodeFlags::BLOCKING))
}

/// Error classification for [`write_staged`].
pub trait StagedWriteError: From<VfsError> {
    /// Returns `true` when `self` represents a backend contract violation
    /// (such as [`VfsError::InvalidInput`] for an out-of-bounds write count or
    /// mismatched backend kind) that must never be masked by prior committed
    /// progress in [`StagedWritePolicy::StreamProgressFirst`].
    fn is_contract_error(&self) -> bool;
}

impl StagedWriteError for VfsError {
    fn is_contract_error(&self) -> bool {
        matches!(self, VfsError::InvalidInput)
    }
}

/// Controls partial-write continuation, error reporting after committed
/// progress, and zero-length probes for [`write_staged`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StagedWritePolicy {
    /// Direct file/device writes: keep looping across partial writes,
    /// propagate errors from `write_chunk` (callers may turn `WouldBlock`
    /// after positive progress into `Ok(0)`), and return immediately for
    /// empty sources without calling `write_chunk`.
    Direct,
    /// Progress-first byte-stream writes (such as TTYs):
    /// - Empty sources invoke `write_chunk(&[])` once for terminal error
    ///   checks (e.g. `EIO`) without reading `src` or waiting for room.
    /// - Once `total > 0` input bytes have been committed, any subsequent
    ///   source read error or non-contract backend error (such as `WouldBlock`,
    ///   `Interrupted`, or `Io`) returns `Ok(total)`. Backend contract
    ///   violations where [`StagedWriteError::is_contract_error`] returns
    ///   `true` (such as [`VfsError::InvalidInput`] from an out-of-bounds
    ///   write count) are never masked and always propagate as `Err`.
    /// - When `nonblocking` is `true`, a short write within a staged chunk
    ///   returns `Ok(total)` immediately, whereas a completely consumed
    ///   chunk may continue to the next chunk.
    StreamProgressFirst {
        /// Return immediately after a partial chunk write.
        nonblocking: bool,
    },
}

/// Copies `src` into caller-supplied `scratch` in bounded chunks and feeds
/// each uncommitted suffix to `write_chunk`.
///
/// # Contract
/// - `src` is read at most once per chunk; retries inside `write_chunk` only
///   observe `&scratch[offset..read]`.
/// - `write_chunk` must return a byte count in `0..=slice.len()`. Returning a
///   count larger than `slice.len()`, or propagating a contract error
///   ([`StagedWriteError::is_contract_error`]), always fails with `Err` even
///   after earlier chunks committed progress.
/// - Returning `Ok(0)` terminates the loop cleanly with `Ok(total)`.
pub fn write_staged<S, E, F>(
    src: &mut S,
    scratch: &mut [u8],
    policy: StagedWritePolicy,
    mut write_chunk: F,
) -> Result<usize, E>
where
    S: Read + IoBuf + ?Sized,
    E: StagedWriteError,
    F: FnMut(&[u8]) -> Result<usize, E>,
{
    let progress_first = matches!(policy, StagedWritePolicy::StreamProgressFirst { .. });
    let nonblocking_short = matches!(
        policy,
        StagedWritePolicy::StreamProgressFirst { nonblocking: true }
    );

    if src.is_empty() {
        if progress_first {
            let written = write_chunk(&[])?;
            if written > 0 {
                return Err(VfsError::InvalidInput.into());
            }
        }
        return Ok(0);
    }
    if scratch.is_empty() {
        return Err(VfsError::InvalidInput.into());
    }

    let mut total = 0usize;
    while !src.is_empty() {
        let limit = src.remaining().min(scratch.len());
        let read = match src.read(&mut scratch[..limit]) {
            Ok(0) => break,
            Ok(read) if read > limit => return Err(VfsError::InvalidInput.into()),
            Ok(read) => read,
            Err(_) if progress_first && total > 0 => return Ok(total),
            Err(err) => return Err(io_error_to_vfs_error(err).into()),
        };

        let mut offset = 0usize;
        while offset < read {
            let remaining = &scratch[offset..read];
            let written = match write_chunk(remaining) {
                Ok(written) => written,
                Err(err) if progress_first && total > 0 && !err.is_contract_error() => {
                    return Ok(total);
                }
                Err(err) => return Err(err),
            };
            if written > remaining.len() {
                return Err(VfsError::InvalidInput.into());
            }
            if written == 0 {
                return Ok(total);
            }
            offset += written;
            total += written;
            if nonblocking_short && offset < read {
                return Ok(total);
            }
        }
    }
    Ok(total)
}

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
        match self {
            Self::Cached(cached) => cached.write_at_with_completion(src, offset, |written| {
                Self::finish_cached_write(cached, written)
            }),
            Self::Direct(location) => Self::write_direct(location, src, offset),
            Self::OpenedRegular { operations, .. } => Self::write_direct(operations, src, offset),
            Self::Opened { io, .. } => Self::write_direct(io.as_ref(), src, offset),
        }
    }

    /// Performs a single non-looping write of caller-staged byte-stream data
    /// through a bound [`OpenedFileIo`] backend.
    ///
    /// Only `STREAM`, non-`PACKET`, non-`BLOCKING` opened backends are accepted;
    /// other backends return [`VfsError::InvalidInput`] without falling back to
    /// regular or record-oriented writes. Returning more bytes than `bytes.len()`
    /// is rejected as a contract violation ([`VfsError::InvalidInput`]).
    pub fn write_stream_once(&self, bytes: &[u8]) -> VfsResult<usize> {
        let Self::Opened { io, .. } = self else {
            return Err(VfsError::InvalidInput);
        };
        if !is_staged_stream_flags(io.flags()) {
            return Err(VfsError::InvalidInput);
        }
        let written = io.write_at(bytes, 0)?;
        if written > bytes.len() {
            return Err(VfsError::InvalidInput);
        }
        Ok(written)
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
        let mut buf = [0; ax_io::DEFAULT_BUF_SIZE];
        let mut wrote_any = false;
        write_staged(
            &mut src,
            &mut buf,
            StagedWritePolicy::Direct,
            |slice| match io.write_at(slice, offset) {
                Ok(written) => {
                    if written <= slice.len() {
                        offset += written as u64;
                        wrote_any |= written > 0;
                    }
                    Ok(written)
                }
                Err(VfsError::WouldBlock) if wrote_any => Ok(0),
                Err(err) => Err(err),
            },
        )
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
        match self {
            Self::Cached(cached) => cached.set_len(len),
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
