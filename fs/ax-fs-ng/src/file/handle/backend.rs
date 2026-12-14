//! Positioned data I/O and page-cache integration.
use alloc::{sync::Arc, vec::Vec};
use core::io::BorrowedCursor;

use ax_io::prelude::*;
use axfs_ng_vfs::{
    FileExtentMap, FileExtentTarget, FileRangeOperation, Location, NodeFlags, NodeType,
    PreallocationMode, VfsError, VfsResult, WritebackPolicy,
};

use crate::{file::cache::CachedFile, io_error_to_vfs_error, vfs_error_to_io_error};

/// Bounds the kernel copy of one write to a packet node.
pub const MAX_PACKET_RECORD: usize = 1 << 17;

/// Bytes of a Direct write staged in kernel memory per exclusive section.
const DIRECT_STAGE_CHUNK: usize = 1 << 20;

/// I/O selected when an operating system opens a special inode.
pub trait OpenedFileIo: Send + Sync {
    fn len(&self) -> VfsResult<u64>;
    fn is_empty(&self) -> VfsResult<bool> {
        self.len().map(|len| len == 0)
    }
    fn flags(&self) -> NodeFlags;
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize>;
    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize>;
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

/// Low-level interface for file operations.
#[derive(Clone)]
pub enum FileBackend {
    /// File I/O goes through the page cache.
    Cached(CachedFile),
    /// File I/O bypasses the page cache and hits the VFS directly.
    Direct(Location),
    /// The opened handle has independent I/O, and the location supplies metadata.
    Opened {
        location: Location,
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

    /// Returns the backend-visible file length.
    pub fn len(&self) -> VfsResult<u64> {
        match self {
            Self::Cached(cached) => Ok(cached.len()),
            Self::Direct(loc) => loc.len(),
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
            Self::Direct(location) => {
                let Some(cached) = CachedFile::for_direct_io(location)? else {
                    return Self::read_direct(location, dst, offset);
                };
                if cached.is_resident() {
                    return cached.read_at(dst, offset);
                }
                Self::read_direct_cached(&cached, location, dst, offset)
            }
            Self::Opened { io, .. } => Self::read_direct(io.as_ref(), dst, offset),
        }
    }

    fn read_direct_cached(
        cached: &CachedFile,
        location: &Location,
        mut dst: impl Write + IoBufMut,
        mut offset: u64,
    ) -> VfsResult<usize> {
        let packet = location.flags().contains(NodeFlags::PACKET);
        let mut stage = Vec::new();
        let mut total = 0usize;
        while !dst.is_full() {
            let chunk_len = dst.remaining_mut().min(DIRECT_STAGE_CHUNK);
            if stage.len() < chunk_len {
                stage
                    .try_reserve_exact(chunk_len - stage.len())
                    .map_err(|_| VfsError::NoMemory)?;
                stage.resize(chunk_len, 0);
            }
            let mut filled = 0usize;
            {
                let _direct = cached.lock_direct_io();
                if let Err(err) = cached.flush_dirty_byte_range(offset, chunk_len) {
                    return if total > 0 { Ok(total) } else { Err(err) };
                }
                let file = match location.entry().as_file() {
                    Ok(file) => file,
                    Err(err) => return if total > 0 { Ok(total) } else { Err(err) },
                };
                while filled < chunk_len {
                    match file.read_at(&mut stage[filled..chunk_len], offset + filled as u64) {
                        Ok(0) => break,
                        Ok(read) => {
                            filled += read;
                            if packet {
                                break;
                            }
                        }
                        Err(_) if filled > 0 || total > 0 => break,
                        Err(err) => return Err(err),
                    }
                }
            }
            if filled == 0 {
                break;
            }
            let mut copied = 0usize;
            while copied < filled {
                match dst.write(&stage[copied..filled]) {
                    Ok(0) => return Ok(total),
                    Ok(n) => {
                        copied += n;
                        total += n;
                        offset += n as u64;
                        if dst.is_full() {
                            return Ok(total);
                        }
                    }
                    Err(_) if total > 0 => return Ok(total),
                    Err(err) => return Err(io_error_to_vfs_error(err)),
                }
            }
            if filled < chunk_len || packet {
                break;
            }
        }
        Ok(total)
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
            Self::Direct(_) | Self::Opened { .. } => self.read_at(dst, offset),
        }
    }

    /// Writes `src` to the file at `offset`.
    pub fn write_at(&self, src: impl Read + IoBuf, offset: u64) -> VfsResult<usize> {
        match self {
            Self::Cached(cached) => cached.write_at_with_completion(src, offset, |written| {
                Self::finish_cached_write(cached, written)
            }),
            Self::Direct(location) => {
                let Some(cached) = CachedFile::for_direct_io(location)? else {
                    return Self::write_direct(location, src, offset);
                };
                if cached.is_resident() {
                    return cached.write_at_with_completion(src, offset, |written| {
                        Self::finish_cached_write(&cached, written)
                    });
                }
                Self::write_direct_cached(&cached, location, src, offset)
            }
            Self::Opened { io, .. } => Self::write_direct(io.as_ref(), src, offset),
        }
    }

    /// Copies up to `limit` bytes of `src` into kernel memory.
    ///
    /// Direct writes hold the mapping barrier, so the (possibly faulting) user
    /// copy must happen before the barrier is raised: a user buffer backed by a
    /// shared mapping of the same file would otherwise wait on itself.
    fn stage_chunk(src: &mut (impl Read + IoBuf), limit: usize) -> VfsResult<Vec<u8>> {
        let len = src.remaining().min(limit);
        let mut buf = Vec::new();
        buf.try_reserve_exact(len).map_err(|_| VfsError::NoMemory)?;
        buf.resize(len, 0);
        let mut filled = 0;
        while filled < len {
            match src.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(read) => filled += read,
                Err(_) if filled > 0 => break,
                Err(err) => return Err(io_error_to_vfs_error(err)),
            }
        }
        buf.truncate(filled);
        Ok(buf)
    }

    fn write_direct_cached(
        cached: &CachedFile,
        location: &Location,
        mut src: impl Read + IoBuf,
        mut offset: u64,
    ) -> VfsResult<usize> {
        let mut total = 0usize;
        while src.remaining() > 0 {
            let chunk = match Self::stage_chunk(&mut src, DIRECT_STAGE_CHUNK) {
                Ok(chunk) => chunk,
                Err(_) if total > 0 => break,
                Err(err) => return Err(err),
            };
            if chunk.is_empty() {
                break;
            }
            match Self::write_direct_chunk(cached, location, &chunk, offset) {
                Ok(written) => {
                    total += written;
                    offset += written as u64;
                    if written < chunk.len() {
                        break;
                    }
                }
                Err(_) if total > 0 => break,
                Err(err) => return Err(err),
            }
        }
        Ok(total)
    }

    fn write_direct_chunk(
        cached: &CachedFile,
        location: &Location,
        chunk: &[u8],
        offset: u64,
    ) -> VfsResult<usize> {
        let guard = match cached.begin_direct_write() {
            Ok(guard) => guard,
            Err(VfsError::ResourceBusy) => {
                return Self::write_direct_fallback_cached(cached, chunk, offset);
            }
            Err(err) => return Err(err),
        };
        match cached.prepare_direct_write(&guard, offset, chunk.len()) {
            Ok(()) => {}
            Err(VfsError::ResourceBusy) => {
                // The fallback takes the same gate; release it first.
                drop(guard);
                return Self::write_direct_fallback_cached(cached, chunk, offset);
            }
            Err(err) => return Err(err),
        }
        match Self::write_direct(location, chunk, offset) {
            Ok(written) => {
                cached.finish_direct_write(&guard, offset, written);
                Ok(written)
            }
            Err(err) => {
                cached.sync_after_direct_write_error(&guard, location, offset);
                Err(err)
            }
        }
    }

    fn write_direct_fallback_cached(
        cached: &CachedFile,
        src: impl Read + IoBuf,
        offset: u64,
    ) -> VfsResult<usize> {
        // Once bytes are committed into the shared cache/mappings, returning an
        // error from post-commit writeback would invite caller retries (especially
        // on append) even though the data is already visible in cache. Best-effort
        // flush here and leave dirty pages for subsequent sync/readback to report
        // any writeback error.
        cached.write_at_with_completion(src, offset, |written| {
            if written != 0 && cached.flush_dirty_byte_range(offset, written).is_ok() {
                let _ = Self::finish_cached_write(cached, written);
            }
            Ok(())
        })
    }

    fn append_direct_fallback_cached(
        cached: &CachedFile,
        src: impl Read + IoBuf,
    ) -> VfsResult<(usize, u64)> {
        cached.append_with_completion(src, |written| {
            if written != 0 {
                let _ = cached.sync(false);
            }
            Ok(())
        })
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
            Self::Opened { .. } => Err(VfsError::InvalidInput),
            Self::Direct(loc) => {
                if loc.flags().contains(NodeFlags::PACKET) {
                    let record = Self::stage_record(src)?;
                    return loc.entry().as_file()?.append(&record);
                }
                let Some(cached) = CachedFile::for_direct_io(loc)? else {
                    let mut end = loc.entry().as_file()?.len()?;
                    let total = Self::append_direct_body(loc, src, &mut end)?;
                    return Ok((total, end));
                };
                if cached.is_resident() {
                    return cached.append_with_completion(src, |written| {
                        Self::finish_cached_write(&cached, written)
                    });
                }
                Self::append_direct_cached(&cached, loc, src)
            }
        }
    }

    fn append_direct_cached(
        cached: &CachedFile,
        loc: &Location,
        mut src: impl Read + IoBuf,
    ) -> VfsResult<(usize, u64)> {
        let mut total = 0usize;
        let mut end = loc.entry().as_file()?.len()?;
        while src.remaining() > 0 {
            let chunk = match Self::stage_chunk(&mut src, DIRECT_STAGE_CHUNK) {
                Ok(chunk) => chunk,
                Err(_) if total > 0 => break,
                Err(err) => return Err(err),
            };
            if chunk.is_empty() {
                break;
            }
            match Self::append_direct_chunk(cached, loc, &chunk) {
                Ok((written, new_end)) => {
                    total += written;
                    end = new_end;
                    if written < chunk.len() {
                        break;
                    }
                }
                Err(_) if total > 0 => break,
                Err(err) => return Err(err),
            }
        }
        Ok((total, end))
    }

    fn append_direct_chunk(
        cached: &CachedFile,
        loc: &Location,
        chunk: &[u8],
    ) -> VfsResult<(usize, u64)> {
        let guard = match cached.begin_direct_write() {
            Ok(guard) => guard,
            Err(VfsError::ResourceBusy) => {
                return Self::append_direct_fallback_cached(cached, chunk);
            }
            Err(err) => return Err(err),
        };
        let mut end = loc.entry().as_file()?.len()?;
        match cached.prepare_direct_append(&guard, end) {
            Ok(()) => {}
            Err(VfsError::ResourceBusy) => {
                drop(guard);
                return Self::append_direct_fallback_cached(cached, chunk);
            }
            Err(err) => return Err(err),
        }
        let initial_end = end;
        match Self::append_direct_body(loc, chunk, &mut end) {
            Ok(total) => {
                if total > 0 {
                    cached.finish_direct_write(&guard, end.saturating_sub(total as u64), total);
                }
                Ok((total, end))
            }
            Err(err) => {
                cached.sync_after_direct_write_error(&guard, loc, initial_end);
                Err(err)
            }
        }
    }

    fn append_direct_body(
        loc: &Location,
        mut src: impl Read + IoBuf,
        end: &mut u64,
    ) -> VfsResult<usize> {
        let mut total = 0;
        while src.remaining() > 0 {
            let chunk = src.remaining().min(ax_io::DEFAULT_BUF_SIZE);
            let written = match src
                .write_to(&mut ax_io::write_fn(|buf| {
                    loc.entry()
                        .as_file()
                        .map_err(vfs_error_to_io_error)?
                        .append(buf)
                        .map_err(vfs_error_to_io_error)
                        .map(|(n, offset)| {
                            *end = offset;
                            n
                        })
                }))
                .map_err(io_error_to_vfs_error)
            {
                Ok(written) => written,
                Err(VfsError::WouldBlock) if total > 0 => break,
                Err(err) => return Err(err),
            };
            if written == 0 {
                break;
            }
            total += written;
            if written < chunk {
                break;
            }
        }
        Ok(total)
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
            Self::Opened { location, .. } => location,
        }
    }

    /// Flushes cached data (and optionally metadata) to disk.
    pub fn sync(&self, data_only: bool) -> VfsResult<()> {
        match self {
            Self::Cached(cached) => cached.sync(data_only),
            Self::Direct(loc) => {
                if let Some(cached) = CachedFile::for_direct_io(loc)? {
                    cached.sync(data_only)
                } else {
                    loc.entry().as_file()?.sync(data_only)
                }
            }
            Self::Opened { io, .. } => io.sync(data_only),
        }
    }

    /// Truncates or extends the file to `len` bytes.
    pub fn set_len(&self, len: u64) -> VfsResult<()> {
        match self {
            Self::Cached(cached) => cached.set_len(len),
            Self::Direct(loc) => {
                if let Some(cached) = CachedFile::for_direct_io(loc)? {
                    cached.set_len(len)
                } else {
                    loc.entry().as_file()?.set_len(len)
                }
            }
            Self::Opened { .. } => Err(VfsError::InvalidInput),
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
            Self::Direct(loc) => {
                if let Some(cached) = CachedFile::for_direct_io(loc)? {
                    cached.operate_range(offset, len, operation)
                } else {
                    loc.entry().as_file()?.operate_range(offset, len, operation)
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
        self.location()
            .entry()
            .as_file()?
            .map_extents(offset, len, target, extent_limit)
    }
}
