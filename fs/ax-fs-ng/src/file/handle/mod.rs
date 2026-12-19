use alloc::sync::Arc;
use core::sync::atomic::{AtomicU8, Ordering};

use ax_io::{SeekFrom, prelude::*};
use axfs_ng_vfs::{
    AtimePolicy, FileExtentMap, FileExtentTarget, FileRangeOperation, InodeMetadataGuard, Location,
    MetadataUpdate, NodeFlags, NodePermission, NodeType, PinnedLocation, PreallocationMode,
    VfsError, VfsResult, path::Path,
};
use axpoll::{IoEvents, Pollable};

use super::{
    access::WriteAccess,
    open::{FileFlags, OpenOptions, OpenResult},
};
use crate::{
    fs_core::FsContext,
    os::sync::{Mutex, MutexGuard},
    vfs_error_to_io_error,
};

mod backend;
mod data;
pub use backend::{FileBackend, MAX_PACKET_RECORD, OpenedFileIo};
pub use data::{FileDataBinding, FileDataHandle};

/// Provides `std::fs::File`-like interface.
pub struct File {
    pub(super) write_access: Option<Arc<WriteAccess>>,
    inner: FileBackend,
    flags: AtomicU8,
    position: Option<Mutex<u64>>,
    // Field drop order keeps the lease through backend/owner destruction.
    mount_lease: Option<PinnedLocation>,
}

const RELATIME_UPDATE_SECONDS: u64 = 24 * 60 * 60;

pub(crate) fn touch_location_atime_at(location: &Location, now: core::time::Duration) {
    if !File::should_touch_atime(location, now) {
        return;
    }
    if let Err(err) = location.touch_atime(now) {
        warn!("Failed to update file atime: {err:?}");
    }
}

/// Updates `location`'s access time according to its mount's [`AtimePolicy`].
pub fn touch_location_atime(location: &Location) {
    touch_location_atime_at(location, crate::os::wall_time());
}

/// Validates common byte-range bounds and in-memory backend support before
/// clearing set-id privilege bits.
pub(crate) fn validate_range_operation(
    offset: u64,
    len: u64,
    operation: FileRangeOperation,
    in_memory: bool,
) -> VfsResult<()> {
    if len == 0 {
        return Err(VfsError::InvalidInput);
    }
    offset.checked_add(len).ok_or(VfsError::FileTooLarge)?;
    if in_memory
        && matches!(
            operation,
            FileRangeOperation::Allocate(PreallocationMode::KeepSize)
                | FileRangeOperation::CollapseRange
                | FileRangeOperation::InsertRange
        )
    {
        return Err(VfsError::OperationNotSupported);
    }
    Ok(())
}

fn cleared_privs_mode(location: &Location) -> VfsResult<Option<NodePermission>> {
    if location.entry().clear_privs_override()? {
        return Ok(None);
    }
    if location.node_type() != NodeType::RegularFile {
        return Ok(None);
    }
    let meta = location.metadata()?;
    let mut updated = meta.mode;
    updated.remove(NodePermission::SET_UID);
    if updated.contains(NodePermission::GROUP_EXEC) {
        updated.remove(NodePermission::SET_GID);
    }
    Ok((updated.bits() != meta.mode.bits()).then_some(updated))
}

/// Clears set-id privilege bits (unless `preserve_privs` is set) and updates
/// `mtime` atomically in a single metadata update before writing data to a
/// regular file while holding the inode lock.
pub(crate) fn prepare_file_write_locked(
    location: &Location,
    guard: &InodeMetadataGuard<'_>,
    preserve_privs: bool,
) -> VfsResult<()> {
    let mode = if preserve_privs {
        None
    } else {
        cleared_privs_mode(location)?
    };
    let mtime = (!location.is_readonly() && !location.entry().write_timestamps_override())
        .then(crate::os::wall_time);
    if mode.is_some() || mtime.is_some() {
        location.update_metadata_locked(
            guard,
            MetadataUpdate {
                mode,
                mtime,
                ..Default::default()
            },
        )?;
    }
    Ok(())
}

/// Updates `mtime` without acquiring the inode lock (for non-regular files and
/// mmap write-fault dirtying).
pub(crate) fn touch_file_modified_time_unlocked(location: &Location) {
    if location.is_readonly() {
        return;
    }
    if let Err(err) = location.touch_mtime(crate::os::wall_time()) {
        warn!("Failed to update file modification metadata: {err:?}");
    }
}

/// A scoped cursor holding this open file description's position mutex.
/// Only completed writes can move the cursor. Do not re-enter position-based
/// operations on this file while the guard is live.
pub struct FileCursor<'a> {
    file: &'a File,
    position: MutexGuard<'a, u64>,
}

impl FileCursor<'_> {
    /// Returns the current offset while the position mutex is held.
    pub fn position(&self) -> u64 {
        *self.position
    }

    /// Writes with the same access, append and accounting rules as [File::write].
    pub fn write(&mut self, src: impl Read + IoBuf) -> ax_io::Result<usize> {
        self.write_with_privs(src, crate::os::current_has_setid_exemption())
    }

    /// Writes with the same access, append and accounting rules as [File::write],
    /// preserving set-id bits when `preserve_privs` is `true`.
    pub fn write_with_privs(
        &mut self,
        src: impl Read + IoBuf,
        preserve_privs: bool,
    ) -> ax_io::Result<usize> {
        self.file.check_write()?;
        if !self.file.location().node_type().is_device()
            && self.file.access(FileFlags::APPEND).is_ok()
        {
            let (written, new_size) = self
                .file
                .append_with_privs(src, preserve_privs)
                .map_err(vfs_error_to_io_error)?;
            if written != 0 {
                *self.position = new_size;
            }
            Ok(written)
        } else {
            self.write_at_current_with_privs(src, preserve_privs)
                .map_err(vfs_error_to_io_error)
        }
    }

    /// Writes at the locked offset, ignoring append like [File::write_at].
    /// Used when the caller has already bounded the write at this position.
    pub fn write_at_current(&mut self, src: impl Read + IoBuf) -> VfsResult<usize> {
        self.write_at_current_with_privs(src, crate::os::current_has_setid_exemption())
    }

    /// Writes at the locked offset while preserving set-id bits when
    /// `preserve_privs` is `true`.
    pub fn write_at_current_with_privs(
        &mut self,
        src: impl Read + IoBuf,
        preserve_privs: bool,
    ) -> VfsResult<usize> {
        let written = self
            .file
            .write_at_with_privs(src, *self.position, preserve_privs)?;
        *self.position += written as u64;
        Ok(written)
    }
}

impl File {
    /// Binds an opened driver's I/O while retaining the inode used for lookup,
    /// permission checks and file metadata.
    pub fn bind_opened_io(mut self, io: Arc<dyn OpenedFileIo>) -> Self {
        self.position = (!io.flags().contains(NodeFlags::STREAM)).then(|| Mutex::new(0));
        self.inner = FileBackend::Opened {
            location: self.location().clone(),
            io,
        };
        self
    }

    /// Creates a low-level file without registering inode write access.
    ///
    /// Use [`OpenOptions`] for ordinary opens. Anonymous pseudo files such as
    /// newly created memfds deliberately bypass executable/write exclusion.
    pub fn new(inner: FileBackend, flags: FileFlags) -> Self {
        // man 2 open: "The file offset is set to the beginning of the file"
        // — initial position is always 0, regardless of O_APPEND.
        // O_APPEND only relocates the offset BEFORE EACH WRITE (handled in
        // `write()` via the `access(FileFlags::APPEND)` branch). Setting
        // initial position to EOF would break read() on RDONLY|APPEND
        // (read sees EOF immediately) — see bug-open-rdonly-append-promotes-rw.
        let position = if inner.flags().contains(NodeFlags::STREAM) {
            None
        } else {
            Some(Mutex::new(0))
        };
        Self {
            write_access: None,
            mount_lease: None,
            inner,
            flags: AtomicU8::new(flags.bits()),
            position,
        }
    }

    /// Builds an open description using the lease from pathname admission.
    pub(super) fn from_admitted(inner: FileBackend, flags: FileFlags, pin: PinnedLocation) -> Self {
        debug_assert!(inner.location().ptr_eq(pin.location()));
        let mut file = Self::new(inner, flags);
        file.mount_lease = Some(pin);
        file
    }

    /// Returns the mount-use lease inherited from pathname admission.
    ///
    /// Low-level anonymous/device files built with `new` may have no lease;
    /// their caller remains responsible for the existing object lifetime.
    pub fn mount_lease(&self) -> Option<&PinnedLocation> {
        self.mount_lease.as_ref()
    }

    /// Returns the writer lease retained by this open file description.
    /// Clone it when a mapping outlives the descriptor that created it.
    pub fn write_access(&self) -> Option<&Arc<WriteAccess>> {
        self.write_access.as_ref()
    }

    /// Opens an existing file for reading.
    pub fn open(context: &FsContext, path: impl AsRef<Path>) -> VfsResult<Self> {
        OpenOptions::new()
            .read(true)
            .open(context, path.as_ref())
            .and_then(OpenResult::into_file)
    }

    /// Opens a file for writing, creating it if it does not exist and
    /// truncating it if it does.
    pub fn create(context: &FsContext, path: impl AsRef<Path>) -> VfsResult<Self> {
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(context, path.as_ref())
            .and_then(OpenResult::into_file)
    }

    /// Checks that the file has the required `flags` and returns the backend.
    pub fn access(&self, flags: FileFlags) -> VfsResult<&FileBackend> {
        if self.flags().contains(flags) && !self.is_path() {
            if !self.location().node_type().is_device()
                && self.inner.location().is_readonly()
                && flags.intersects(FileFlags::WRITE | FileFlags::APPEND)
            {
                return Err(VfsError::ReadOnlyFilesystem);
            }
            Ok(&self.inner)
        } else {
            Err(VfsError::BadFileDescriptor)
        }
    }

    /// Returns `true` if this is a path-only handle (no I/O permitted).
    pub fn is_path(&self) -> bool {
        self.flags().contains(FileFlags::PATH)
    }

    /// Returns the access flags this file was opened with.
    pub fn flags(&self) -> FileFlags {
        FileFlags::from_bits_truncate(self.flags.load(Ordering::Acquire))
    }

    /// Atomically sets or clears a single flag bit.
    pub fn set_flag(&self, flag: FileFlags, enabled: bool) {
        let bits = flag.bits();
        if enabled {
            self.flags.fetch_or(bits, Ordering::AcqRel);
        } else {
            self.flags.fetch_and(!bits, Ordering::AcqRel);
        }
    }

    /// Returns the file's current read/write cursor, or `None` for stream
    /// nodes (sockets / pipes / `STREAM`-flagged) that have no addressable
    /// position. Read-only snapshot; does not move the cursor.
    pub fn position(&self) -> Option<u64> {
        self.position.as_ref().map(|m| *m.lock())
    }

    /// Whether this description has a cursor, without acquiring it.
    pub fn has_position(&self) -> bool {
        self.position.is_some()
    }

    /// Locks the cursor for sequential I/O. Streams have no cursor.
    pub fn lock_cursor(&self) -> Option<FileCursor<'_>> {
        let position = self.position.as_ref()?;
        #[cfg(test)]
        tests::before_cursor_lock(self);
        Some(FileCursor {
            file: self,
            position: position.lock(),
        })
    }

    /// Stages one read and commits only the prefix accepted by the destination.
    /// Returns (bytes read, bytes written). Other cursor users can run between
    /// chunks, never between staging and committing a single chunk.
    ///
    /// Pass the destination description for a positioned output. The callback
    /// must use the supplied writer without reacquiring either cursor. Return
    /// exactly the number of bytes accepted, or an error if none were written.
    pub fn transfer_chunk<E: From<VfsError>>(
        &self,
        output: Option<&File>,
        buf: &mut [u8],
        write: impl FnOnce(&[u8], Option<&mut FileCursor<'_>>) -> Result<usize, E>,
    ) -> Result<(usize, usize), E> {
        if buf.is_empty() {
            return Ok((0, 0));
        }
        // The borrowed descriptions stay live and immovable for this call.
        // Order their sleepable mutexes by identity, independent of fd or inode.
        let shared = output.is_some_and(|out| core::ptr::eq(self, out));
        let distinct = output.filter(|_| !shared);
        let (input, mut dest) = if let Some(out) = distinct
            && core::ptr::from_ref(out) < core::ptr::from_ref(self)
        {
            let dest = out.lock_cursor();
            (self.lock_cursor(), dest)
        } else {
            (self.lock_cursor(), distinct.and_then(File::lock_cursor))
        };
        let mut input = input.ok_or(VfsError::InvalidInput)?;
        let read = self.read_for_io(&mut *buf, input.position())?;
        if read == 0 {
            return Ok((0, 0));
        }
        let written = if shared {
            // The destination write advances the one shared cursor.
            write(&buf[..read], Some(&mut input))?
        } else {
            let written = write(&buf[..read], dest.as_mut())?;
            if written > read {
                return Err(VfsError::InvalidInput.into());
            }
            *input.position += written as u64;
            written
        };
        Ok((read, written))
    }

    /// Returns a reference to the underlying [`FileBackend`].
    pub fn backend(&self) -> VfsResult<&FileBackend> {
        self.access(FileFlags::empty())?;
        Ok(&self.inner)
    }

    /// I/O flags selected for this description, independent of inode metadata.
    pub fn io_flags(&self) -> NodeFlags {
        self.inner.flags()
    }

    /// Returns a reference to the underlying [`Location`].
    pub fn location(&self) -> &Location {
        self.inner.location()
    }

    fn should_touch_atime(location: &Location, now: core::time::Duration) -> bool {
        if location.is_readonly() {
            return false;
        }
        match location.mountpoint().mount_options().atime {
            AtimePolicy::Never => false,
            AtimePolicy::Strict => true,
            AtimePolicy::Relative => {
                let Ok(meta) = location.metadata() else {
                    return false;
                };
                meta.mtime >= meta.atime
                    || meta.ctime >= meta.atime
                    || now
                        .as_secs()
                        .checked_sub(meta.atime.as_secs())
                        .is_some_and(|elapsed| elapsed >= RELATIME_UPDATE_SECONDS)
            }
        }
    }

    fn touch_atime_at(&self, now: core::time::Duration) {
        touch_location_atime_at(self.inner.location(), now);
    }

    fn touch_atime(&self) {
        self.touch_atime_at(crate::os::wall_time());
    }

    /// Reads a number of bytes starting from a given offset.
    pub fn read_at(&self, dst: impl Write + IoBufMut, offset: u64) -> VfsResult<usize> {
        let requested = !dst.is_full();
        let read = self.access(FileFlags::READ)?.read_at(dst, offset)?;
        if read > 0 || (requested && self.location().node_type() == NodeType::RegularFile) {
            self.touch_atime();
        }
        Ok(read)
    }

    /// Writes a number of bytes starting from a given offset.
    pub fn write_at(&self, src: impl Read + IoBuf, offset: u64) -> VfsResult<usize> {
        self.write_at_with_privs(src, offset, crate::os::current_has_setid_exemption())
    }

    /// Writes a number of bytes starting from a given offset while preserving
    /// `S_ISUID` and executable `S_ISGID` bits (used for `CAP_FSETID` across
    /// asynchronous workers and overlayfs delegation).
    pub fn write_at_preserving_privs(
        &self,
        src: impl Read + IoBuf,
        offset: u64,
    ) -> VfsResult<usize> {
        self.write_at_with_privs(src, offset, true)
    }

    fn write_at_with_privs(
        &self,
        src: impl Read + IoBuf,
        offset: u64,
        preserve_privs: bool,
    ) -> VfsResult<usize> {
        let file = self.access(FileFlags::WRITE)?;
        if file.location().node_type() == NodeType::RegularFile && !src.is_empty() {
            file.location().with_inode_lock(|guard| {
                file.write_at_with_prepare_and_privs(src, offset, preserve_privs, || {
                    prepare_file_write_locked(file.location(), guard, preserve_privs)
                })
            })
        } else {
            let written = if preserve_privs {
                file.write_at_preserving_privs(src, offset)?
            } else {
                file.write_at(src, offset)?
            };
            if written > 0 {
                touch_file_modified_time_unlocked(file.location());
            }
            Ok(written)
        }
    }

    /// Appends bytes to the end of the file atomically and returns
    /// `(bytes_written, new_file_size)`.
    pub fn append_at_end(&self, src: impl Read + IoBuf) -> VfsResult<(usize, u64)> {
        self.append_with_privs(src, crate::os::current_has_setid_exemption())
    }

    /// Appends bytes to the end of the file while preserving `S_ISUID` and
    /// executable `S_ISGID` bits.
    pub fn append_at_end_preserving_privs(
        &self,
        src: impl Read + IoBuf,
    ) -> VfsResult<(usize, u64)> {
        self.append_with_privs(src, true)
    }

    fn append_with_privs(
        &self,
        src: impl Read + IoBuf,
        preserve_privs: bool,
    ) -> VfsResult<(usize, u64)> {
        let file = self.access(FileFlags::WRITE)?;
        if file.location().node_type() == NodeType::RegularFile && !src.is_empty() {
            file.location().with_inode_lock(|guard| {
                file.append_with_prepare_and_privs(src, preserve_privs, || {
                    prepare_file_write_locked(file.location(), guard, preserve_privs)
                })
            })
        } else {
            let (written, new_size) = if preserve_privs {
                file.append_preserving_privs(src)?
            } else {
                file.append(src)?
            };
            if written != 0 {
                touch_file_modified_time_unlocked(file.location());
            }
            Ok((written, new_size))
        }
    }

    /// Truncates or extends the file to `len` bytes.
    pub fn set_len(&self, len: u64) -> VfsResult<()> {
        self.set_len_with_privs(len, crate::os::current_has_setid_exemption())
    }

    /// Truncates or extends the file to `len` bytes while preserving set-id bits.
    pub fn set_len_preserving_privs(&self, len: u64) -> VfsResult<()> {
        self.set_len_with_privs(len, true)
    }

    fn set_len_with_privs(&self, len: u64, preserve_privs: bool) -> VfsResult<()> {
        let file = self.access(FileFlags::WRITE)?;
        if file.location().node_type() == NodeType::RegularFile {
            file.location().with_inode_lock(|guard| {
                file.set_len_with_prepare_and_privs(len, preserve_privs, || {
                    prepare_file_write_locked(file.location(), guard, preserve_privs)
                })
            })
        } else {
            if preserve_privs {
                file.set_len_preserving_privs(len)?;
            } else {
                file.set_len(len)?;
            }
            touch_file_modified_time_unlocked(file.location());
            Ok(())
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
        self.operate_range_with_privs(
            offset,
            len,
            operation,
            crate::os::current_has_setid_exemption(),
        )
    }

    /// Applies a storage or mapping operation to a byte range while preserving
    /// set-id bits.
    pub fn operate_range_preserving_privs(
        &self,
        offset: u64,
        len: u64,
        operation: FileRangeOperation,
    ) -> VfsResult<()> {
        self.operate_range_with_privs(offset, len, operation, true)
    }

    fn operate_range_with_privs(
        &self,
        offset: u64,
        len: u64,
        operation: FileRangeOperation,
        preserve_privs: bool,
    ) -> VfsResult<()> {
        let file = self.access(FileFlags::WRITE)?;
        let in_memory = match file {
            FileBackend::Cached(cached) => cached.in_memory(),
            FileBackend::Direct(_) | FileBackend::OpenedRegular { .. } => false,
            FileBackend::Opened { .. } => return Err(VfsError::OperationNotSupported),
        };
        validate_range_operation(offset, len, operation, in_memory)?;
        if file.location().node_type() == NodeType::RegularFile {
            file.location().with_inode_lock(|guard| {
                file.operate_range_with_prepare_and_privs(
                    offset,
                    len,
                    operation,
                    preserve_privs,
                    || prepare_file_write_locked(file.location(), guard, preserve_privs),
                )
            })
        } else {
            if preserve_privs {
                file.operate_range_preserving_privs(offset, len, operation)?;
            } else {
                file.operate_range(offset, len, operation)?;
            }
            touch_file_modified_time_unlocked(file.location());
            Ok(())
        }
    }

    /// Queries allocated file-to-device mappings without changing file state.
    pub fn map_extents(
        &self,
        offset: u64,
        len: u64,
        target: FileExtentTarget,
        extent_limit: usize,
    ) -> VfsResult<FileExtentMap> {
        self.access(FileFlags::empty())?
            .map_extents(offset, len, target, extent_limit)
    }

    /// Attempts to sync OS-internal file content and metadata to disk.
    ///
    /// If `data_only` is `true`, only the file data is synced, not the
    /// metadata.
    pub fn sync(&self, data_only: bool) -> VfsResult<()> {
        self.access(FileFlags::empty())?;
        self.inner.sync(data_only)
    }

    /// Reads at an explicit offset with the access accounting of [Self::read].
    pub fn read_for_io(&self, dst: impl Write + IoBufMut, offset: u64) -> VfsResult<usize> {
        self.read_at(dst, offset)
    }

    /// Reads data from the current position, advancing the cursor.
    pub fn read(&self, dst: impl Write + IoBufMut) -> ax_io::Result<usize> {
        if let Some(pos) = self.position.as_ref() {
            let mut pos = pos.lock();
            self.read_for_io(dst, *pos)
                .map_err(vfs_error_to_io_error)
                .inspect(|n| {
                    *pos += *n as u64;
                })
        } else {
            self.read_for_io(dst, 0).map_err(vfs_error_to_io_error)
        }
    }

    fn check_write(&self) -> ax_io::Result<()> {
        // O_RDONLY|O_APPEND must not grant write access.
        self.access(FileFlags::WRITE)
            .map_err(vfs_error_to_io_error)?;
        Ok(())
    }

    /// Writes data at the current position (or appends), advancing the cursor.
    pub fn write(&self, src: impl Read + IoBuf) -> ax_io::Result<usize> {
        if let Some(mut writer) = self.lock_cursor() {
            writer.write(src)
        } else {
            self.check_write()?;
            self.write_at(src, 0).map_err(vfs_error_to_io_error)
        }
    }

    /// Flushes any internally buffered data. Currently a no-op.
    pub fn flush(&self) -> ax_io::Result {
        self.access(FileFlags::empty())
            .map_err(vfs_error_to_io_error)?;
        Ok(())
    }
}

impl Read for &File {
    fn read(&mut self, buf: &mut [u8]) -> ax_io::Result<usize> {
        (*self).read(buf)
    }
}

impl Write for &File {
    fn write(&mut self, buf: &[u8]) -> ax_io::Result<usize> {
        (*self).write(buf)
    }

    fn flush(&mut self) -> ax_io::Result {
        (*self).flush()
    }
}

impl Seek for &File {
    fn seek(&mut self, pos: SeekFrom) -> ax_io::Result<u64> {
        self.access(FileFlags::empty())
            .map_err(vfs_error_to_io_error)?;

        if let Some(guard) = self.position.as_ref() {
            let mut guard = guard.lock();
            let new_pos = match pos {
                SeekFrom::Start(pos) => pos,
                SeekFrom::End(off) => {
                    let size = self.inner.len().map_err(vfs_error_to_io_error)?;
                    size.checked_add_signed(off)
                        .ok_or(ax_io::Error::InvalidInput)?
                }
                SeekFrom::Current(off) => guard
                    .checked_add_signed(off)
                    .ok_or(ax_io::Error::InvalidInput)?,
            };
            *guard = new_pos;
            Ok(new_pos)
        } else {
            Ok(0)
        }
    }
}

impl Pollable for File {
    fn poll(&self) -> IoEvents {
        IoEvents::IN | IoEvents::OUT
    }

    unsafe fn register_shared(
        &self,
        _sink: &mut dyn axpoll::SharedRegistrationSink,
        _events: IoEvents,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;
    use core::{
        any::Any,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
        time::Duration,
    };

    use axfs_ng_vfs::{
        DeviceId, DirEntry, FileNode, Filesystem, FilesystemOps, Metadata, MetadataUpdate,
        Mountpoint, NodeOps, NodePermission, NodeType, Reference, RegularFileOps, StatFs,
        WritebackPolicy,
    };

    use super::*;

    #[derive(Clone)]
    struct TestFilesystem {
        domain: Arc<axfs_ng_vfs::VfsDomain>,
        readonly: bool,
    }

    #[derive(Default)]
    struct TimestampTracker {
        atime_updates: AtomicUsize,
        mtime_updates: AtomicUsize,
    }

    impl TimestampTracker {
        fn total(&self) -> usize {
            self.atime_updates.load(Ordering::Relaxed) + self.mtime_updates.load(Ordering::Relaxed)
        }
    }

    impl FilesystemOps for TestFilesystem {
        fn domain(&self) -> &Arc<axfs_ng_vfs::VfsDomain> {
            &self.domain
        }

        fn name(&self) -> &str {
            "file-handle-test"
        }

        fn is_readonly(&self) -> bool {
            self.readonly
        }

        fn root_dir(&self) -> DirEntry {
            test_entry(Arc::new(MetadataTrackingTestFile::new(
                self.clone(),
                Arc::new(TimestampTracker::default()),
            )))
        }

        fn stat(&self) -> VfsResult<StatFs> {
            Err(VfsError::InvalidInput)
        }
    }

    struct MetadataTrackingTestFile {
        filesystem: TestFilesystem,
        tracker: Arc<TimestampTracker>,
        times: std::sync::Mutex<(Duration, Duration, Duration)>,
        read_record_size: Option<usize>,
        packet_record: Option<Arc<std::sync::Mutex<alloc::vec::Vec<u8>>>>,
        allow_plain_writes: bool,
    }

    impl MetadataTrackingTestFile {
        fn fixture(readonly: bool) -> Self {
            Self::new(
                TestFilesystem {
                    domain: axfs_ng_vfs::VfsDomain::new(),
                    readonly,
                },
                Arc::new(TimestampTracker::default()),
            )
        }

        fn into_location(self) -> Location {
            let fs = Filesystem::new(&self.filesystem.domain, Arc::new(self.filesystem.clone()));
            Location::new(Mountpoint::new_root(&fs), test_entry(Arc::new(self)))
        }

        fn new(filesystem: TestFilesystem, tracker: Arc<TimestampTracker>) -> Self {
            Self {
                filesystem,
                tracker,
                times: std::sync::Mutex::new((Duration::ZERO, Duration::ZERO, Duration::ZERO)),
                read_record_size: None,
                packet_record: None,
                allow_plain_writes: false,
            }
        }

        fn set_times(&self, atime: Duration, mtime: Duration, ctime: Duration) {
            *self.times.lock().unwrap() = (atime, mtime, ctime);
        }
    }

    impl NodeOps for MetadataTrackingTestFile {
        fn inode(&self) -> u64 {
            1
        }

        fn metadata(&self) -> VfsResult<Metadata> {
            let (atime, mtime, ctime) = *self.times.lock().unwrap();
            Ok(Metadata {
                device: 1,
                inode: self.inode(),
                nlink: 1,
                mode: NodePermission::default(),
                node_type: NodeType::RegularFile,
                uid: 0,
                gid: 0,
                size: 1,
                block_size: 1,
                blocks: 1,
                rdev: DeviceId::default(),
                atime,
                mtime,
                ctime,
            })
        }

        fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()> {
            let mut times = self.times.lock().unwrap();
            if let Some(atime) = update.atime {
                times.0 = atime;
                self.tracker.atime_updates.fetch_add(1, Ordering::Relaxed);
            }
            if let Some(mtime) = update.mtime {
                times.1 = mtime;
                self.tracker.mtime_updates.fetch_add(1, Ordering::Relaxed);
            }
            Ok(())
        }

        fn filesystem(&self) -> &dyn FilesystemOps {
            &self.filesystem
        }

        fn sync(&self, _data_only: bool) -> VfsResult<()> {
            Ok(())
        }

        fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
            self
        }

        fn flags(&self) -> NodeFlags {
            if self.packet_record.is_some() {
                NodeFlags::NON_CACHEABLE | NodeFlags::PACKET
            } else if self.read_record_size.is_some() {
                NodeFlags::NON_CACHEABLE
            } else {
                NodeFlags::empty()
            }
        }
    }

    impl RegularFileOps for MetadataTrackingTestFile {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
            if let Some(record) = &self.packet_record {
                let record = record.lock().unwrap();
                if offset >= record.len() as u64 {
                    return Ok(0);
                }
                let record = &record[offset as usize..];
                let count = record.len().min(buf.len());
                buf[..count].copy_from_slice(&record[..count]);
                return Ok(count);
            }
            if let Some(record_size) = self.read_record_size {
                let record = offset as usize / record_size;
                if record >= 3 {
                    return Ok(0);
                }
                if buf.len() < record_size {
                    return Err(VfsError::InvalidInput);
                }
                buf[..record_size].fill(b'A' + record as u8);
                return Ok(record_size);
            }
            if offset == 0
                && let Some(byte) = buf.first_mut()
            {
                *byte = 0;
                Ok(1)
            } else {
                Ok(0)
            }
        }

        fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
            if let Some(record) = &self.packet_record {
                if offset != 0 || buf.last() == Some(&0xff) {
                    return Err(VfsError::InvalidInput);
                }
                *record.lock().unwrap() = buf.to_vec();
                return Ok(buf.len());
            }
            if self.allow_plain_writes {
                return Ok(buf.len());
            }
            Err(VfsError::ReadOnlyFilesystem)
        }

        fn write_without_timestamps(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
            self.write_at(buf, offset)
        }

        fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
            self.write_at(buf, 0).map(|count| (count, count as u64))
        }

        fn validate_set_len(&self, _len: u64) -> VfsResult<()> {
            if self.allow_plain_writes {
                Ok(())
            } else {
                Err(VfsError::ReadOnlyFilesystem)
            }
        }

        fn set_len(&self, _len: u64) -> VfsResult<()> {
            if self.allow_plain_writes {
                Ok(())
            } else {
                Err(VfsError::ReadOnlyFilesystem)
            }
        }
    }

    fn test_entry(node: Arc<MetadataTrackingTestFile>) -> DirEntry {
        DirEntry::new_file(FileNode::new(node), Reference::root())
    }

    /// State shared by every description opened on one append provider.
    struct AppendProviderState {
        contents: std::sync::Mutex<Vec<u8>>,
        /// Sizes of the buffers handed to `append`, in call order.
        chunks: std::sync::Mutex<Vec<usize>>,
        /// Maximum number of bytes accepted by one append call.
        limit: AtomicUsize,
        packet: AtomicBool,
    }

    impl AppendProviderState {
        fn new() -> Self {
            Self {
                contents: std::sync::Mutex::new(Vec::new()),
                chunks: std::sync::Mutex::new(Vec::new()),
                limit: AtomicUsize::new(usize::MAX),
                packet: AtomicBool::new(false),
            }
        }
    }

    /// An opened I/O provider that owns the data of one description.
    struct AppendProvider {
        state: Arc<AppendProviderState>,
    }

    impl OpenedFileIo for AppendProvider {
        fn len(&self) -> VfsResult<u64> {
            Ok(self.state.contents.lock().unwrap().len() as u64)
        }

        fn flags(&self) -> NodeFlags {
            if self.state.packet.load(Ordering::Relaxed) {
                NodeFlags::NON_CACHEABLE | NodeFlags::PACKET
            } else {
                NodeFlags::NON_CACHEABLE
            }
        }

        fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
            let contents = self.state.contents.lock().unwrap();
            if offset >= contents.len() as u64 {
                return Ok(0);
            }
            let contents = &contents[offset as usize..];
            let count = contents.len().min(buf.len());
            buf[..count].copy_from_slice(&contents[..count]);
            Ok(count)
        }

        fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
            let mut contents = self.state.contents.lock().unwrap();
            let offset = offset as usize;
            if offset > contents.len() {
                return Err(VfsError::InvalidInput);
            }
            contents.resize(offset + buf.len(), 0);
            contents[offset..offset + buf.len()].copy_from_slice(buf);
            Ok(buf.len())
        }

        fn supports_append(&self) -> bool {
            true
        }

        fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
            self.state.chunks.lock().unwrap().push(buf.len());
            let limit = self.state.limit.load(Ordering::Relaxed);
            let count = buf.len().min(limit);
            let mut contents = self.state.contents.lock().unwrap();
            contents.extend_from_slice(&buf[..count]);
            Ok((count, contents.len() as u64))
        }

        fn sync(&self, _data_only: bool) -> VfsResult<()> {
            Ok(())
        }
    }

    fn appended_file(state: &Arc<AppendProviderState>) -> File {
        let location = MetadataTrackingTestFile::fixture(false).into_location();
        File::new(
            FileBackend::new_direct(location),
            FileFlags::READ | FileFlags::WRITE | FileFlags::APPEND,
        )
        .bind_opened_io(Arc::new(AppendProvider {
            state: state.clone(),
        }))
    }

    #[test]
    fn opened_provider_append_reports_the_new_end_and_stops_at_a_short_write() {
        let state = Arc::new(AppendProviderState::new());
        let file = appended_file(&state);

        // The provider owns the append, and its end offset becomes the cursor.
        assert_eq!(file.write(&b"abc"[..]).unwrap(), 3);
        assert_eq!(file.position(), Some(3));
        assert_eq!(state.contents.lock().unwrap().as_slice(), b"abc");

        // A provider that accepts less than offered ends the append there.
        state.limit.store(2, Ordering::Relaxed);
        assert_eq!(file.write(&b"wxyz"[..]).unwrap(), 2);
        assert_eq!(file.position(), Some(5));
        assert_eq!(state.contents.lock().unwrap().as_slice(), b"abcwx");
    }

    #[test]
    fn opened_provider_append_stages_a_whole_packet_record() {
        let state = Arc::new(AppendProviderState::new());
        state.packet.store(true, Ordering::Relaxed);
        let file = appended_file(&state);

        // A packet file receives the complete record in one staged write.
        let payload = vec![7; ax_io::DEFAULT_BUF_SIZE + 128];
        // The mutable slice reference selects the chunked transfer path that
        // a regular file would use for the same payload.
        let mut chunked: &[u8] = payload.as_slice();
        let input: &mut &[u8] = &mut chunked;
        assert_eq!(file.write(input).unwrap(), payload.len());
        assert_eq!(state.chunks.lock().unwrap().as_slice(), &[payload.len()]);
        assert_eq!(file.position(), Some(payload.len() as u64));
    }

    #[test]
    fn opened_provider_append_stops_on_large_slice_short_write_and_drains_segmented_deque() {
        struct SegmentedDeque(alloc::collections::VecDeque<u8>);

        impl ax_io::IoBuf for SegmentedDeque {
            fn remaining(&self) -> usize {
                self.0.len()
            }
        }

        impl ax_io::Read for SegmentedDeque {
            fn read(&mut self, buf: &mut [u8]) -> ax_io::Result<usize> {
                let (front, _) = self.0.as_slices();
                let count = front.len().min(buf.len());
                buf[..count].copy_from_slice(&front[..count]);
                self.0.drain(..count);
                Ok(count)
            }
        }

        // A contiguous slice larger than DEFAULT_BUF_SIZE must stop immediately
        // after a single backend short write without issuing a second call.
        let state = Arc::new(AppendProviderState::new());
        state.limit.store(4500, Ordering::Relaxed);
        let file = appended_file(&state);
        let payload = vec![b'x'; 5000];
        assert!(payload.len() > ax_io::DEFAULT_BUF_SIZE);
        assert_eq!(file.write(&payload[..]).unwrap(), 4500);
        assert_eq!(state.chunks.lock().unwrap().as_slice(), &[5000]);
        assert_eq!(file.position(), Some(4500));
        assert_eq!(state.contents.lock().unwrap().len(), 4500);

        // A segmented VecDeque whose two ring slices are both non-empty must
        // append all bytes across both segments when each segment is fully accepted.
        let state = Arc::new(AppendProviderState::new());
        let file = appended_file(&state);
        let mut deque = alloc::collections::VecDeque::with_capacity(16);
        let cap = deque.capacity();
        let head_drop = cap / 2;
        deque.extend((0..cap).map(|i| b'a' + (i % 26) as u8));
        deque.drain(..head_drop);
        deque.extend((0..head_drop).map(|i| b'A' + (i % 26) as u8));
        let (front, back) = deque.as_slices();
        assert!(!front.is_empty() && !back.is_empty());
        let front_len = front.len();
        let back_len = back.len();
        let expected: Vec<u8> = front.iter().chain(back.iter()).copied().collect();

        assert_eq!(file.write(SegmentedDeque(deque)).unwrap(), expected.len());
        assert_eq!(
            state.chunks.lock().unwrap().as_slice(),
            &[front_len, back_len]
        );
        assert_eq!(
            state.contents.lock().unwrap().as_slice(),
            expected.as_slice()
        );
        assert_eq!(file.position(), Some(expected.len() as u64));
    }

    #[cfg(feature = "vfs")]
    mod opened_operations {
        use alloc::vec::Vec;

        use axfs_ng_vfs::{
            AccessPolicy, AllowAllPolicy, OpenAccess, PreallocationMode,
            tree::{DirSchema, DirectRwFsFileOps, SimpleDir, SimpleFs, SpecialFsFile},
        };

        use super::*;

        #[derive(Default)]
        struct OpenState {
            modes: std::sync::Mutex<Vec<OpenAccess>>,
            active: AtomicUsize,
            reject_write: AtomicBool,
        }

        struct OpenFile {
            state: Arc<OpenState>,
            contents: std::sync::Mutex<Vec<u8>>,
            captured: bool,
        }

        impl DirectRwFsFileOps for OpenFile {
            fn flags(&self) -> NodeFlags {
                if self.captured {
                    NodeFlags::NON_CACHEABLE | NodeFlags::PACKET
                } else {
                    NodeFlags::NON_CACHEABLE
                }
            }

            fn open(&self, access: OpenAccess) -> VfsResult<Option<Self>> {
                let mut modes = self.state.modes.lock().unwrap();
                modes.push(access);
                if access.contains(OpenAccess::WRITE)
                    && self.state.reject_write.load(Ordering::Relaxed)
                {
                    return Err(VfsError::PermissionDenied);
                }
                self.state.active.fetch_add(1, Ordering::Relaxed);
                Ok(Some(Self {
                    state: self.state.clone(),
                    contents: std::sync::Mutex::new(vec![modes.len() as u8]),
                    captured: true,
                }))
            }

            fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
                let contents = self.contents.lock().unwrap();
                if offset >= contents.len() as u64 {
                    return Ok(0);
                }
                let contents = &contents[offset as usize..];
                let count = contents.len().min(buf.len());
                buf[..count].copy_from_slice(&contents[..count]);
                Ok(count)
            }

            fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
                if offset != 0 || buf.last() == Some(&0xff) {
                    return Err(VfsError::InvalidInput);
                }
                *self.contents.lock().unwrap() = buf.to_vec();
                Ok(buf.len())
            }
        }

        impl Drop for OpenFile {
            fn drop(&mut self) {
                if self.captured {
                    self.state.active.fetch_sub(1, Ordering::Relaxed);
                }
            }
        }

        struct DenyAccess;

        impl AccessPolicy for DenyAccess {
            fn check_access(&self, _node: &Location, _required: NodePermission) -> VfsResult<()> {
                Err(VfsError::PermissionDenied)
            }

            fn check_sticky_delete(&self, parent: &Location, node: &Location) -> VfsResult<()> {
                AllowAllPolicy.check_sticky_delete(parent, node)
            }

            fn check_hard_link(&self, node: &Location) -> VfsResult<()> {
                AllowAllPolicy.check_hard_link(node)
            }
        }

        #[test]
        fn opens_capture_authorized_io_without_replacing_inode_identity() {
            let state = Arc::new(OpenState::default());
            let captured = state.clone();
            let filesystem = SimpleFs::new_with(
                crate::filesystem_domain(),
                "per-open-file-test".into(),
                0,
                move |fs| {
                    let mut entries = DirSchema::new();
                    entries.add(
                        "view",
                        SpecialFsFile::new_regular_with_perm(
                            fs.clone(),
                            OpenFile {
                                state: captured,
                                contents: std::sync::Mutex::new(vec![0]),
                                captured: false,
                            },
                            NodePermission::from_bits_truncate(0o644),
                        ),
                    );
                    SimpleDir::new_maker(fs, Arc::new(entries))
                },
            );
            let location = Location::new(Mountpoint::new_root(&filesystem), filesystem.root_dir())
                .lookup_no_follow("view")
                .unwrap();
            let open = |options: &OpenOptions| {
                options
                    .open_loc(location.clone())
                    .unwrap()
                    .into_file()
                    .unwrap()
            };
            let mut read_write = OpenOptions::new();
            read_write.read(true).write(true);
            assert!(matches!(
                read_write.open_loc_with_credentials(location.clone(), &DenyAccess),
                Err(VfsError::PermissionDenied)
            ));
            assert!(state.modes.lock().unwrap().is_empty());

            let first = open(&read_write);
            let second = open(&read_write);
            assert_eq!(state.active.load(Ordering::Relaxed), 2);
            assert!(Arc::ptr_eq(
                first.location().entry().as_file().unwrap().inner(),
                location.entry().as_file().unwrap().inner()
            ));
            first.write_at(&[42][..], 0).unwrap();
            assert!(first.io_flags().contains(NodeFlags::PACKET));
            assert!(!location.flags().contains(NodeFlags::PACKET));
            let shared = first.backend().unwrap().clone();
            let mut byte = [0];
            shared.read_at(&mut byte[..], 0).unwrap();
            assert_eq!(byte, [42]);
            second.read_at(&mut byte[..], 0).unwrap();
            assert_eq!(byte, [2]);

            let payload = vec![7; ax_io::DEFAULT_BUF_SIZE + 128];
            let mut invalid = vec![9; payload.len()];
            *invalid.last_mut().unwrap() = 0xff;
            assert_eq!(first.write_at(&payload[..], 0).unwrap(), payload.len());
            let mut received = vec![0; payload.len()];
            assert_eq!(first.read_at(&mut received[..], 0).unwrap(), payload.len());
            assert_eq!(received, payload);
            assert!(matches!(
                first.write_at(&invalid[..], 0),
                Err(VfsError::InvalidInput)
            ));
            assert_eq!(first.read_at(&mut received[..], 0).unwrap(), payload.len());
            assert_eq!(received, payload);

            let appender = open(OpenOptions::new().read(true).write(true).append(true));
            assert_eq!(appender.write(&[11][..]).unwrap(), 1);
            assert_eq!(appender.read_at(&mut byte[..], 0).unwrap(), 1);
            assert_eq!(byte, [11]);
            let mut input = &invalid[..];
            assert!(matches!(
                appender.write(&mut input),
                Err(ax_io::Error::InvalidInput)
            ));
            assert_eq!(appender.read_at(&mut byte[..], 0).unwrap(), 1);
            assert_eq!(byte, [11]);
            let mut input = &payload[..];
            assert_eq!(appender.write(&mut input).unwrap(), payload.len());
            assert_eq!(
                appender.read_at(&mut received[..], 0).unwrap(),
                payload.len()
            );
            assert_eq!(received, payload);
            drop(appender);
            drop(first);
            assert_eq!(state.active.load(Ordering::Relaxed), 2);
            drop(shared);
            assert_eq!(state.active.load(Ordering::Relaxed), 1);
            drop(second);
            assert_eq!(state.active.load(Ordering::Relaxed), 0);

            state.reject_write.store(true, Ordering::Relaxed);
            let mut write = OpenOptions::new();
            write.write(true).truncate(true);
            assert!(matches!(
                write.open_loc(location.clone()),
                Err(VfsError::PermissionDenied)
            ));
            assert_eq!(state.active.load(Ordering::Relaxed), 0);
            let readonly = open(OpenOptions::new().read(true).truncate(true));
            readonly.read_at(&mut byte[..], 0).unwrap();
            assert_eq!(byte, [5]);
            drop(readonly);
            drop(open(OpenOptions::new().append(true)));
            let captures = state.modes.lock().unwrap().len();
            let path = open(OpenOptions::new().read(true).write(true).path(true));
            assert!(path.is_path());
            assert_eq!(state.modes.lock().unwrap().len(), captures);
            assert_eq!(state.active.load(Ordering::Relaxed), 0);
            assert_eq!(
                *state.modes.lock().unwrap(),
                [
                    OpenAccess::READ | OpenAccess::WRITE,
                    OpenAccess::READ | OpenAccess::WRITE,
                    OpenAccess::READ | OpenAccess::WRITE,
                    OpenAccess::WRITE,
                    OpenAccess::READ,
                    OpenAccess::empty(),
                ]
            );
        }

        /// State shared by the inode and every description opened on it.
        struct PerOpenState {
            /// `(is_per_open, new_len)` of every `set_len` call.
            truncations: std::sync::Mutex<Vec<(bool, u64)>>,
            fail_truncate: AtomicBool,
            contents: std::sync::Mutex<Vec<u8>>,
        }

        impl PerOpenState {
            fn new() -> Self {
                Self {
                    truncations: std::sync::Mutex::new(Vec::new()),
                    fail_truncate: AtomicBool::new(false),
                    contents: std::sync::Mutex::new(Vec::new()),
                }
            }
        }

        /// A regular file whose open hook hands out private descriptions.
        struct PerOpenTestFile {
            filesystem: TestFilesystem,
            state: Arc<PerOpenState>,
            per_open: bool,
        }

        impl PerOpenTestFile {
            fn new(state: Arc<PerOpenState>) -> Self {
                Self {
                    filesystem: TestFilesystem {
                        domain: axfs_ng_vfs::VfsDomain::new(),
                        readonly: false,
                    },
                    state,
                    per_open: false,
                }
            }

            fn into_location(self) -> Location {
                let fs =
                    Filesystem::new(&self.filesystem.domain, Arc::new(self.filesystem.clone()));
                let entry = DirEntry::new_file(FileNode::new(Arc::new(self)), Reference::root());
                Location::new(Mountpoint::new_root(&fs), entry)
            }
        }

        impl NodeOps for PerOpenTestFile {
            fn inode(&self) -> u64 {
                2
            }

            fn metadata(&self) -> VfsResult<Metadata> {
                Ok(Metadata {
                    device: 1,
                    inode: self.inode(),
                    nlink: 1,
                    mode: NodePermission::default(),
                    node_type: NodeType::RegularFile,
                    uid: 0,
                    gid: 0,
                    size: self.state.contents.lock().unwrap().len() as u64,
                    block_size: 1,
                    blocks: 1,
                    rdev: DeviceId::default(),
                    atime: Duration::ZERO,
                    mtime: Duration::ZERO,
                    ctime: Duration::ZERO,
                })
            }

            fn update_metadata(&self, _update: MetadataUpdate) -> VfsResult<()> {
                Ok(())
            }

            fn filesystem(&self) -> &dyn FilesystemOps {
                &self.filesystem
            }

            fn sync(&self, _data_only: bool) -> VfsResult<()> {
                Ok(())
            }

            fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
                self
            }

            fn flags(&self) -> NodeFlags {
                NodeFlags::NON_CACHEABLE
            }
        }

        impl RegularFileOps for PerOpenTestFile {
            fn open(&self, _access: OpenAccess) -> VfsResult<Option<FileNode>> {
                Ok(Some(FileNode::new(Arc::new(Self {
                    filesystem: self.filesystem.clone(),
                    state: self.state.clone(),
                    per_open: true,
                }))))
            }

            fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
                let contents = self.state.contents.lock().unwrap();
                if offset >= contents.len() as u64 {
                    return Ok(0);
                }
                let contents = &contents[offset as usize..];
                let count = contents.len().min(buf.len());
                buf[..count].copy_from_slice(&contents[..count]);
                Ok(count)
            }

            fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
                let mut contents = self.state.contents.lock().unwrap();
                let offset = offset as usize;
                if offset > contents.len() {
                    return Err(VfsError::InvalidInput);
                }
                contents.resize(offset + buf.len(), 0);
                contents[offset..offset + buf.len()].copy_from_slice(buf);
                Ok(buf.len())
            }

            fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
                let mut contents = self.state.contents.lock().unwrap();
                contents.extend_from_slice(buf);
                Ok((buf.len(), contents.len() as u64))
            }

            fn validate_set_len(&self, _len: u64) -> VfsResult<()> {
                if self.state.fail_truncate.load(Ordering::Relaxed) {
                    return Err(VfsError::ReadOnlyFilesystem);
                }
                Ok(())
            }

            fn set_len(&self, len: u64) -> VfsResult<()> {
                self.state
                    .truncations
                    .lock()
                    .unwrap()
                    .push((self.per_open, len));
                if self.state.fail_truncate.load(Ordering::Relaxed) {
                    return Err(VfsError::ReadOnlyFilesystem);
                }
                self.state.contents.lock().unwrap().truncate(len as usize);
                Ok(())
            }
        }

        #[test]
        fn per_open_truncate_reaches_the_open_operations_and_releases_the_writer_lease() {
            let state = Arc::new(PerOpenState::new());
            let location = PerOpenTestFile::new(state.clone()).into_location();

            let file = OpenOptions::new()
                .write(true)
                .truncate(true)
                .open_loc(location.clone())
                .unwrap()
                .into_file()
                .unwrap();
            // The truncation belongs to this description, not to the inode.
            assert_eq!(state.truncations.lock().unwrap().as_slice(), &[(true, 0)]);
            assert!(file.write_access().is_some());
            drop(file);

            state.fail_truncate.store(true, Ordering::Relaxed);
            assert!(matches!(
                OpenOptions::new()
                    .write(true)
                    .truncate(true)
                    .open_loc(location.clone()),
                Err(VfsError::ReadOnlyFilesystem)
            ));
            // A leaked writer lease would keep this inode out of new executors.
            assert!(crate::file::ExecutableFile::acquire(location).is_ok());
        }

        struct OpenedRegularPrivState {
            mode: std::sync::Mutex<NodePermission>,
            times: std::sync::Mutex<(Duration, Duration, Duration)>,
            clock: AtomicUsize,
            mtime_updates: AtomicUsize,
            contents: std::sync::Mutex<Vec<u8>>,
            location: std::sync::Mutex<Option<Location>>,
            per_open_flags: std::sync::Mutex<NodeFlags>,
            fail_truncate: AtomicBool,
            reject_nonzero_set_len: AtomicBool,
            op_calls: AtomicUsize,
            last_op_per_open: std::sync::Mutex<Option<bool>>,
            last_op_lock_held: std::sync::Mutex<Option<bool>>,
            last_op_mode: std::sync::Mutex<Option<NodePermission>>,
            last_op_preserving_privs: std::sync::Mutex<Option<bool>>,
            last_update_lock_held: std::sync::Mutex<Option<bool>>,
            range_ops: std::sync::Mutex<Vec<(u64, u64, FileRangeOperation, bool)>>,
        }

        impl OpenedRegularPrivState {
            fn new(mode: NodePermission) -> Self {
                Self {
                    mode: std::sync::Mutex::new(mode),
                    times: std::sync::Mutex::new((Duration::ZERO, Duration::ZERO, Duration::ZERO)),
                    clock: AtomicUsize::new(0),
                    mtime_updates: AtomicUsize::new(0),
                    contents: std::sync::Mutex::new(b"initial".to_vec()),
                    location: std::sync::Mutex::new(None),
                    per_open_flags: std::sync::Mutex::new(
                        NodeFlags::NON_CACHEABLE | NodeFlags::PACKET,
                    ),
                    fail_truncate: AtomicBool::new(false),
                    reject_nonzero_set_len: AtomicBool::new(false),
                    op_calls: AtomicUsize::new(0),
                    last_op_per_open: std::sync::Mutex::new(None),
                    last_op_lock_held: std::sync::Mutex::new(None),
                    last_op_mode: std::sync::Mutex::new(None),
                    last_op_preserving_privs: std::sync::Mutex::new(None),
                    last_update_lock_held: std::sync::Mutex::new(None),
                    range_ops: std::sync::Mutex::new(Vec::new()),
                }
            }

            fn inode_lock_held(&self) -> bool {
                self.location
                    .lock()
                    .unwrap()
                    .as_ref()
                    .expect("location must be registered")
                    .inode_lock()
                    .try_lock()
                    .is_none()
            }

            fn record_op(&self, per_open: bool, preserving_privs: bool) {
                self.op_calls.fetch_add(1, Ordering::Relaxed);
                *self.last_op_per_open.lock().unwrap() = Some(per_open);
                *self.last_op_lock_held.lock().unwrap() = Some(self.inode_lock_held());
                *self.last_op_mode.lock().unwrap() = Some(*self.mode.lock().unwrap());
                *self.last_op_preserving_privs.lock().unwrap() = Some(preserving_privs);
            }
        }

        struct OpenedRegularPrivFile {
            filesystem: TestFilesystem,
            state: Arc<OpenedRegularPrivState>,
            per_open: bool,
        }

        impl OpenedRegularPrivFile {
            fn new(state: Arc<OpenedRegularPrivState>) -> Self {
                Self {
                    filesystem: TestFilesystem {
                        domain: axfs_ng_vfs::VfsDomain::new(),
                        readonly: false,
                    },
                    state,
                    per_open: false,
                }
            }

            fn into_location(self) -> Location {
                let fs =
                    Filesystem::new(&self.filesystem.domain, Arc::new(self.filesystem.clone()));
                let entry = DirEntry::new_file(FileNode::new(Arc::new(self)), Reference::root());
                Location::new(Mountpoint::new_root(&fs), entry)
            }
        }

        impl NodeOps for OpenedRegularPrivFile {
            fn inode(&self) -> u64 {
                3
            }

            fn metadata(&self) -> VfsResult<Metadata> {
                let (atime, mtime, ctime) = *self.state.times.lock().unwrap();
                Ok(Metadata {
                    device: 1,
                    inode: self.inode(),
                    nlink: 1,
                    mode: *self.state.mode.lock().unwrap(),
                    node_type: NodeType::RegularFile,
                    uid: 0,
                    gid: 0,
                    size: self.state.contents.lock().unwrap().len() as u64,
                    block_size: 4096,
                    blocks: 1,
                    rdev: DeviceId::default(),
                    atime,
                    mtime,
                    ctime,
                })
            }

            fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()> {
                *self.state.last_update_lock_held.lock().unwrap() =
                    Some(self.state.inode_lock_held());
                let mut changed = false;
                if let Some(mode) = update.mode {
                    *self.state.mode.lock().unwrap() = mode;
                    changed = true;
                }
                let mut times = self.state.times.lock().unwrap();
                if update.mtime.is_some() {
                    let tick = Duration::from_secs(
                        self.state.clock.fetch_add(1, Ordering::Relaxed) as u64 + 1,
                    );
                    times.1 = tick;
                    times.2 = tick;
                    self.state.mtime_updates.fetch_add(1, Ordering::Relaxed);
                } else if changed {
                    let tick = Duration::from_secs(
                        self.state.clock.fetch_add(1, Ordering::Relaxed) as u64 + 1,
                    );
                    times.2 = tick;
                }
                Ok(())
            }

            fn len(&self) -> VfsResult<u64> {
                Ok(self.state.contents.lock().unwrap().len() as u64)
            }

            fn filesystem(&self) -> &dyn FilesystemOps {
                &self.filesystem
            }

            fn sync(&self, _data_only: bool) -> VfsResult<()> {
                Ok(())
            }

            fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
                self
            }

            fn flags(&self) -> NodeFlags {
                if self.per_open {
                    *self.state.per_open_flags.lock().unwrap()
                } else {
                    NodeFlags::NON_CACHEABLE
                }
            }
        }

        impl RegularFileOps for OpenedRegularPrivFile {
            fn open(&self, _access: OpenAccess) -> VfsResult<Option<FileNode>> {
                Ok(Some(FileNode::new(Arc::new(Self {
                    filesystem: self.filesystem.clone(),
                    state: self.state.clone(),
                    per_open: true,
                }))))
            }

            fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
                let contents = self.state.contents.lock().unwrap();
                let offset = usize::try_from(offset).map_err(|_| VfsError::InvalidInput)?;
                if offset >= contents.len() {
                    return Ok(0);
                }
                let count = (contents.len() - offset).min(buf.len());
                buf[..count].copy_from_slice(&contents[offset..offset + count]);
                Ok(count)
            }

            fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
                self.state.record_op(self.per_open, false);
                let mut contents = self.state.contents.lock().unwrap();
                let offset = usize::try_from(offset).map_err(|_| VfsError::InvalidInput)?;
                let end = offset
                    .checked_add(buf.len())
                    .ok_or(VfsError::FileTooLarge)?;
                if contents.len() < end {
                    contents.resize(end, 0);
                }
                contents[offset..end].copy_from_slice(buf);
                Ok(buf.len())
            }

            fn write_at_preserving_privs(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
                self.state.record_op(self.per_open, true);
                let mut contents = self.state.contents.lock().unwrap();
                let offset = usize::try_from(offset).map_err(|_| VfsError::InvalidInput)?;
                let end = offset
                    .checked_add(buf.len())
                    .ok_or(VfsError::FileTooLarge)?;
                if contents.len() < end {
                    contents.resize(end, 0);
                }
                contents[offset..end].copy_from_slice(buf);
                Ok(buf.len())
            }

            fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
                self.state.record_op(self.per_open, false);
                let mut contents = self.state.contents.lock().unwrap();
                contents.extend_from_slice(buf);
                Ok((buf.len(), contents.len() as u64))
            }

            fn append_preserving_privs(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
                self.state.record_op(self.per_open, true);
                let mut contents = self.state.contents.lock().unwrap();
                contents.extend_from_slice(buf);
                Ok((buf.len(), contents.len() as u64))
            }

            fn validate_set_len(&self, len: u64) -> VfsResult<()> {
                if self.state.fail_truncate.load(Ordering::Acquire) {
                    return Err(VfsError::ReadOnlyFilesystem);
                }
                if len != 0 && self.state.reject_nonzero_set_len.load(Ordering::Acquire) {
                    return Err(VfsError::InvalidInput);
                }
                Ok(())
            }

            fn set_len(&self, len: u64) -> VfsResult<()> {
                self.validate_set_len(len)?;
                self.state.record_op(self.per_open, false);
                let len = usize::try_from(len).map_err(|_| VfsError::FileTooLarge)?;
                self.state.contents.lock().unwrap().resize(len, 0);
                Ok(())
            }

            fn set_len_preserving_privs(&self, len: u64) -> VfsResult<()> {
                self.validate_set_len(len)?;
                self.state.record_op(self.per_open, true);
                let len = usize::try_from(len).map_err(|_| VfsError::FileTooLarge)?;
                self.state.contents.lock().unwrap().resize(len, 0);
                Ok(())
            }

            fn validate_range_operation(
                &self,
                _offset: u64,
                _len: u64,
                _operation: FileRangeOperation,
            ) -> VfsResult<()> {
                Ok(())
            }

            fn operate_range(
                &self,
                offset: u64,
                len: u64,
                operation: FileRangeOperation,
            ) -> VfsResult<()> {
                self.state.record_op(self.per_open, false);
                self.state
                    .range_ops
                    .lock()
                    .unwrap()
                    .push((offset, len, operation, false));
                Ok(())
            }

            fn operate_range_preserving_privs(
                &self,
                offset: u64,
                len: u64,
                operation: FileRangeOperation,
            ) -> VfsResult<()> {
                self.state.record_op(self.per_open, true);
                self.state
                    .range_ops
                    .lock()
                    .unwrap()
                    .push((offset, len, operation, true));
                Ok(())
            }
        }

        #[test]
        fn opened_regular_clears_setid_and_updates_timestamps_under_inode_lock() {
            let setid_mode = NodePermission::from_bits_truncate(0o6755);
            let cleared_mode = NodePermission::from_bits_truncate(0o0755);
            let state = Arc::new(OpenedRegularPrivState::new(setid_mode));
            let location = OpenedRegularPrivFile::new(state.clone()).into_location();
            *state.location.lock().unwrap() = Some(location.clone());

            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open_loc(location.clone())
                .unwrap()
                .into_file()
                .unwrap();
            assert!(matches!(
                file.backend().unwrap(),
                FileBackend::OpenedRegular { .. }
            ));
            assert!(file.io_flags().contains(NodeFlags::PACKET));
            assert!(!location.flags().contains(NodeFlags::PACKET));

            let append_file = OpenOptions::new()
                .read(true)
                .write(true)
                .append(true)
                .open_loc(location.clone())
                .unwrap()
                .into_file()
                .unwrap();
            assert!(matches!(
                append_file.backend().unwrap(),
                FileBackend::OpenedRegular { .. }
            ));
            assert!(append_file.io_flags().contains(NodeFlags::PACKET));

            // Oversized packet writes fail before clearing set-id bits or touching timestamps.
            let oversized = alloc::vec![0u8; MAX_PACKET_RECORD + 1];
            let before_oversized = location.metadata().unwrap();
            assert_eq!(
                file.write_at(&oversized[..], 0),
                Err(VfsError::InvalidInput)
            );
            assert_eq!(
                append_file.append_at_end(&oversized[..]),
                Err(VfsError::InvalidInput)
            );
            let after_oversized = location.metadata().unwrap();
            assert_eq!(after_oversized.mode.bits(), setid_mode.bits());
            assert_eq!(after_oversized.mtime, before_oversized.mtime);
            assert_eq!(after_oversized.ctime, before_oversized.ctime);
            assert_eq!(state.mtime_updates.load(Ordering::Relaxed), 0);
            assert_eq!(state.op_calls.load(Ordering::Relaxed), 0);

            let rearm_setid = || {
                location
                    .update_metadata(MetadataUpdate {
                        mode: Some(setid_mode),
                        ..Default::default()
                    })
                    .unwrap();
            };

            let assert_mutated = |expected_updates: usize, before: &Metadata| {
                let after = location.metadata().unwrap();
                assert_eq!(after.mode.bits(), cleared_mode.bits());
                assert!(after.mtime > before.mtime);
                assert!(after.ctime > before.ctime);
                assert_eq!(
                    state.mtime_updates.load(Ordering::Relaxed),
                    expected_updates
                );
                assert_eq!(*state.last_update_lock_held.lock().unwrap(), Some(true));
                assert_eq!(*state.last_op_per_open.lock().unwrap(), Some(true));
                assert_eq!(*state.last_op_lock_held.lock().unwrap(), Some(true));
                assert_eq!(
                    state.last_op_mode.lock().unwrap().map(|m| m.bits()),
                    Some(cleared_mode.bits())
                );
            };

            let before = location.metadata().unwrap();
            assert_eq!(file.write_at(&b"hello"[..], 0).unwrap(), 5);
            assert_mutated(1, &before);

            rearm_setid();
            let before = location.metadata().unwrap();
            assert_eq!(append_file.write(&b"!"[..]).unwrap(), 1);
            assert_mutated(2, &before);

            rearm_setid();
            let before = location.metadata().unwrap();
            file.set_len(3).unwrap();
            assert_mutated(3, &before);

            rearm_setid();
            let before = location.metadata().unwrap();
            let truncated = OpenOptions::new()
                .write(true)
                .truncate(true)
                .open_loc(location.clone())
                .unwrap()
                .into_file()
                .unwrap();
            assert!(truncated.io_flags().contains(NodeFlags::PACKET));
            assert!(!location.flags().contains(NodeFlags::PACKET));
            assert_mutated(4, &before);
            assert_eq!(state.contents.lock().unwrap().len(), 0);

            *state.location.lock().unwrap() = None;
        }

        #[test]
        fn opened_regular_covers_range_ops_preserving_privs_validate_set_len_and_stream() {
            let setid_mode = NodePermission::from_bits_truncate(0o6755);
            let cleared_mode = NodePermission::from_bits_truncate(0o0755);
            let state = Arc::new(OpenedRegularPrivState::new(setid_mode));
            let location = OpenedRegularPrivFile::new(state.clone()).into_location();
            *state.location.lock().unwrap() = Some(location.clone());

            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open_loc(location.clone())
                .unwrap()
                .into_file()
                .unwrap();
            let append_file = OpenOptions::new()
                .read(true)
                .write(true)
                .append(true)
                .open_loc(location.clone())
                .unwrap()
                .into_file()
                .unwrap();

            // Rejected validate_set_len must not clear set-id bits or advance mtime/ctime.
            state.reject_nonzero_set_len.store(true, Ordering::Release);
            let before_reject = location.metadata().unwrap();
            assert_eq!(file.set_len(4), Err(VfsError::InvalidInput));
            state.reject_nonzero_set_len.store(false, Ordering::Release);
            state.fail_truncate.store(true, Ordering::Release);
            assert!(matches!(
                OpenOptions::new()
                    .write(true)
                    .truncate(true)
                    .open_loc(location.clone()),
                Err(VfsError::ReadOnlyFilesystem)
            ));
            state.fail_truncate.store(false, Ordering::Release);
            let after_reject = location.metadata().unwrap();
            assert_eq!(after_reject.mode.bits(), setid_mode.bits());
            assert_eq!(after_reject.mtime, before_reject.mtime);
            assert_eq!(after_reject.ctime, before_reject.ctime);
            assert_eq!(state.mtime_updates.load(Ordering::Relaxed), 0);
            assert_eq!(state.op_calls.load(Ordering::Relaxed), 0);

            // Regular operate_range clears set-id and dispatches to the per-open node.
            let before = location.metadata().unwrap();
            file.operate_range(0, 4, FileRangeOperation::PunchHole)
                .unwrap();
            let after = location.metadata().unwrap();
            assert_eq!(after.mode.bits(), cleared_mode.bits());
            assert!(after.mtime > before.mtime);
            assert!(after.ctime > before.ctime);
            assert_eq!(*state.last_op_per_open.lock().unwrap(), Some(true));
            assert_eq!(*state.last_op_lock_held.lock().unwrap(), Some(true));
            assert_eq!(*state.last_op_preserving_privs.lock().unwrap(), Some(false));

            // Rearm set-id and verify all *_preserving_privs paths keep set-id bits
            // while still updating timestamps and routing to per-open preserving hooks.
            location
                .update_metadata(MetadataUpdate {
                    mode: Some(setid_mode),
                    ..Default::default()
                })
                .unwrap();
            let assert_preserved = |expected_updates: usize, before: &Metadata| {
                let after = location.metadata().unwrap();
                assert_eq!(after.mode.bits(), setid_mode.bits());
                assert!(after.mtime > before.mtime);
                assert!(after.ctime > before.ctime);
                assert_eq!(
                    state.mtime_updates.load(Ordering::Relaxed),
                    expected_updates
                );
                assert_eq!(*state.last_update_lock_held.lock().unwrap(), Some(true));
                assert_eq!(*state.last_op_per_open.lock().unwrap(), Some(true));
                assert_eq!(*state.last_op_lock_held.lock().unwrap(), Some(true));
                assert_eq!(*state.last_op_preserving_privs.lock().unwrap(), Some(true));
            };

            let before = location.metadata().unwrap();
            assert_eq!(file.write_at_preserving_privs(&b"keep"[..], 0).unwrap(), 4);
            assert_preserved(2, &before);

            let before = location.metadata().unwrap();
            assert_eq!(
                append_file
                    .append_at_end_preserving_privs(&b"!"[..])
                    .unwrap()
                    .0,
                1
            );
            assert_preserved(3, &before);

            let before = location.metadata().unwrap();
            file.set_len_preserving_privs(5).unwrap();
            assert_preserved(4, &before);

            let before = location.metadata().unwrap();
            file.operate_range_preserving_privs(
                1,
                3,
                FileRangeOperation::ZeroRange(PreallocationMode::KeepSize),
            )
            .unwrap();
            assert_preserved(5, &before);
            assert_eq!(
                state.range_ops.lock().unwrap().as_slice(),
                &[
                    (0, 4, FileRangeOperation::PunchHole, false),
                    (
                        1,
                        3,
                        FileRangeOperation::ZeroRange(PreallocationMode::KeepSize),
                        true
                    ),
                ]
            );

            // Per-open NodeFlags::STREAM disables cursor state even when the inode
            // itself is not a stream, while still running under inode-lock write prep.
            *state.per_open_flags.lock().unwrap() = NodeFlags::NON_CACHEABLE | NodeFlags::STREAM;
            let stream_file = OpenOptions::new()
                .read(true)
                .write(true)
                .open_loc(location.clone())
                .unwrap()
                .into_file()
                .unwrap();
            assert!(matches!(
                stream_file.backend().unwrap(),
                FileBackend::OpenedRegular { .. }
            ));
            assert!(stream_file.io_flags().contains(NodeFlags::STREAM));
            assert!(!location.flags().contains(NodeFlags::STREAM));
            assert!(!stream_file.has_position());
            assert_eq!(stream_file.position(), None);
            assert_eq!((&stream_file).seek(SeekFrom::Start(4)).unwrap(), 0);

            let before = location.metadata().unwrap();
            assert_eq!(stream_file.write(&b"stream"[..]).unwrap(), 6);
            let after = location.metadata().unwrap();
            assert_eq!(after.mode.bits(), cleared_mode.bits());
            assert!(after.mtime > before.mtime);
            assert!(after.ctime > before.ctime);
            assert_eq!(*state.last_op_per_open.lock().unwrap(), Some(true));
            assert_eq!(*state.last_op_lock_held.lock().unwrap(), Some(true));
            assert_eq!(stream_file.position(), None);

            let mut buf = [0u8; 6];
            assert_eq!(stream_file.read(&mut buf[..]).unwrap(), 6);
            assert_eq!(&buf, b"stream");
            assert_eq!(stream_file.position(), None);

            *state.location.lock().unwrap() = None;
        }
    }

    #[test]
    fn readonly_file_read_skips_metadata_update() {
        let node = MetadataTrackingTestFile::fixture(true);
        let tracker = node.tracker.clone();
        let location = node.into_location();
        let file = File::new(FileBackend::new_direct(location), FileFlags::READ);
        let mut byte = [0];
        assert_eq!(file.read(&mut byte[..]).unwrap(), 1);
        assert_eq!(tracker.total(), 0);
        drop(file);
        assert_eq!(tracker.total(), 0);
    }

    #[test]
    fn writable_file_read_updates_atime_immediately_and_not_on_drop() {
        let node = MetadataTrackingTestFile::fixture(false);
        let tracker = node.tracker.clone();
        let location = node.into_location();

        let file = File::new(FileBackend::new_direct(location), FileFlags::READ);
        let mut byte = [0];
        assert_eq!(file.read(&mut byte[..]).unwrap(), 1);
        assert_eq!(tracker.atime_updates.load(Ordering::Relaxed), 1);
        assert_eq!(tracker.mtime_updates.load(Ordering::Relaxed), 0);

        // Zero-length read must not update atime.
        let mut empty = [];
        assert_eq!(file.read_at(&mut empty[..], 0).unwrap(), 0);
        assert_eq!(tracker.atime_updates.load(Ordering::Relaxed), 1);

        // Closing the handle must not perform a deferred timestamp update.
        drop(file);
        assert_eq!(tracker.atime_updates.load(Ordering::Relaxed), 1);
        assert_eq!(tracker.mtime_updates.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn relatime_and_strictatime_follow_linux_mount_policies() {
        let domain = axfs_ng_vfs::VfsDomain::new();
        let test_fs = TestFilesystem {
            domain: domain.clone(),
            readonly: false,
        };
        let tracker = Arc::new(TimestampTracker::default());
        let filesystem = Filesystem::new(&domain, Arc::new(test_fs.clone()));
        let mountpoint = Mountpoint::new_root(&filesystem);
        mountpoint
            .set_mount_options(axfs_ng_vfs::MountOptions {
                atime: AtimePolicy::Relative,
                ..Default::default()
            })
            .unwrap();
        let node = Arc::new(MetadataTrackingTestFile::new(test_fs, tracker.clone()));
        let location = Location::new(mountpoint.clone(), test_entry(node.clone()));
        let file = File::new(FileBackend::new_direct(location.clone()), FileFlags::READ);

        // Fresh atime (> mtime and > ctime, < 24h old) skips atime updates on read.
        let now = Duration::from_secs(1_000_000);
        node.set_times(
            Duration::from_secs(950_000),
            Duration::from_secs(900_000),
            Duration::from_secs(900_000),
        );
        file.touch_atime_at(now);
        assert_eq!(tracker.atime_updates.load(Ordering::Relaxed), 0);

        // Just under 24h (86399s elapsed) still skips.
        node.set_times(
            Duration::from_secs(1_000_000 - (RELATIME_UPDATE_SECONDS - 1)),
            Duration::from_secs(100),
            Duration::from_secs(100),
        );
        file.touch_atime_at(now);
        assert_eq!(tracker.atime_updates.load(Ordering::Relaxed), 0);

        // At >= 24h elapsed, relatime updates atime.
        node.set_times(
            Duration::from_secs(1_000_000 - RELATIME_UPDATE_SECONDS),
            Duration::from_secs(100),
            Duration::from_secs(100),
        );
        file.touch_atime_at(now);
        assert_eq!(tracker.atime_updates.load(Ordering::Relaxed), 1);
        assert_eq!(location.metadata().unwrap().atime, now);
        assert_eq!(location.metadata().unwrap().ctime, Duration::from_secs(100));

        // Subsequent read with fresh atime skips again.
        file.touch_atime_at(now + Duration::from_secs(60));
        assert_eq!(tracker.atime_updates.load(Ordering::Relaxed), 1);

        // mtime >= atime or ctime >= atime triggers relatime update.
        node.set_times(
            Duration::from_secs(900_000),
            Duration::from_secs(900_000),
            Duration::from_secs(800_000),
        );
        file.touch_atime_at(now);
        assert_eq!(tracker.atime_updates.load(Ordering::Relaxed), 2);

        node.set_times(
            Duration::from_secs(900_000),
            Duration::from_secs(800_000),
            Duration::from_secs(950_000),
        );
        file.touch_atime_at(now);
        assert_eq!(tracker.atime_updates.load(Ordering::Relaxed), 3);

        // Strict atime updates even when atime is newer than mtime/ctime and within 24h.
        mountpoint
            .set_mount_options(axfs_ng_vfs::MountOptions {
                atime: AtimePolicy::Strict,
                ..Default::default()
            })
            .unwrap();
        node.set_times(
            Duration::from_secs(999_999),
            Duration::from_secs(100),
            Duration::from_secs(100),
        );
        let mut byte = [0];
        assert_eq!(file.read(&mut byte[..]).unwrap(), 1);
        assert_eq!(tracker.atime_updates.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn noatime_mount_skips_atime_update_on_read() {
        let node = MetadataTrackingTestFile::fixture(false);
        let tracker = node.tracker.clone();
        let location = node.into_location();
        location
            .mountpoint()
            .set_mount_options(axfs_ng_vfs::MountOptions {
                atime: AtimePolicy::Never,
                ..Default::default()
            })
            .unwrap();
        let file = File::new(FileBackend::new_direct(location), FileFlags::READ);
        let mut byte = [0];
        assert_eq!(file.read(&mut byte[..]).unwrap(), 1);
        drop(file);
        assert_eq!(tracker.total(), 0);
    }

    #[test]
    fn writable_file_write_and_truncate_update_mtime_only_without_drop_clobber() {
        let mut node = MetadataTrackingTestFile::fixture(false);
        let tracker = node.tracker.clone();
        node.allow_plain_writes = true;
        let location = node.into_location();

        let file = File::new(
            FileBackend::new_direct(location),
            FileFlags::READ | FileFlags::WRITE,
        );
        // Zero-byte write must not update timestamps.
        assert_eq!(file.write(&b""[..]).unwrap(), 0);
        assert_eq!(tracker.total(), 0);

        // Non-empty write updates mtime immediately and never touches atime.
        assert_eq!(file.write(&b"abc"[..]).unwrap(), 3);
        assert_eq!(tracker.atime_updates.load(Ordering::Relaxed), 0);
        assert_eq!(tracker.mtime_updates.load(Ordering::Relaxed), 1);

        // Positioned write updates mtime immediately and never touches atime.
        assert_eq!(file.write_at(&b"x"[..], 1).unwrap(), 1);
        assert_eq!(tracker.atime_updates.load(Ordering::Relaxed), 0);
        assert_eq!(tracker.mtime_updates.load(Ordering::Relaxed), 2);

        // Truncate updates mtime immediately and never touches atime.
        file.set_len(1).unwrap();
        assert_eq!(tracker.atime_updates.load(Ordering::Relaxed), 0);
        assert_eq!(tracker.mtime_updates.load(Ordering::Relaxed), 3);

        // Dropping the file must not perform any deferred timestamp write.
        drop(file);
        assert_eq!(tracker.atime_updates.load(Ordering::Relaxed), 0);
        assert_eq!(tracker.mtime_updates.load(Ordering::Relaxed), 3);
    }

    std::thread_local! {
        static CURSOR_LOCKS: core::cell::RefCell<Option<alloc::vec::Vec<usize>>> =
            const { core::cell::RefCell::new(None) };
    }

    // Observe attempts before blocking so recursive locking fails immediately.
    pub(super) fn before_cursor_lock(file: &File) {
        CURSOR_LOCKS.with_borrow_mut(|trace| {
            if let Some(locks) = trace {
                let id = core::ptr::from_ref(file).addr();
                assert!(!locks.contains(&id), "recursive cursor lock");
                locks.push(id);
            }
        });
    }

    #[test]
    fn transfer_locks_each_description_once_in_the_same_order_in_both_directions() {
        let mut node = MetadataTrackingTestFile::fixture(false);
        node.packet_record = Some(Arc::new(std::sync::Mutex::new(b"abcdef".to_vec())));
        let location = node.into_location();
        let open = || {
            File::new(
                FileBackend::new_direct(location.clone()),
                FileFlags::READ | FileFlags::WRITE,
            )
        };
        let (a, b) = (open(), open());

        let transfer = |mut src: &File, mut dst: &File| {
            src.seek(SeekFrom::Start(0)).unwrap();
            dst.seek(SeekFrom::Start(0)).unwrap();
            CURSOR_LOCKS.set(Some(alloc::vec::Vec::with_capacity(2)));
            let progress =
                src.transfer_chunk::<VfsError>(Some(dst), &mut [0; 3], |bytes, writer| {
                    assert!(src.position.as_ref().unwrap().try_lock().is_none());
                    assert!(dst.position.as_ref().unwrap().try_lock().is_none());
                    assert_eq!(bytes, b"abc");
                    writer.unwrap().write_at_current(bytes)
                });
            let locks = CURSOR_LOCKS.take().unwrap();
            assert_eq!(progress.unwrap(), (3, 3));
            assert_eq!(src.position(), Some(3));
            assert_eq!(dst.position(), Some(3));
            locks
        };

        let a_id = core::ptr::from_ref(&a).addr();
        let b_id = core::ptr::from_ref(&b).addr();
        let mut ordered = [a_id, b_id];
        ordered.sort_unstable();
        assert_eq!(transfer(&a, &b), ordered);
        assert_eq!(transfer(&b, &a), ordered);
        assert_eq!(transfer(&a, &a), [a_id]);
    }

    #[test]
    fn short_transfer_reserves_the_cursor_until_the_consumer_accepts_a_prefix() {
        let mut node = MetadataTrackingTestFile::fixture(true);
        node.packet_record = Some(Arc::new(std::sync::Mutex::new(b"abcdefgh".to_vec())));
        let location = node.into_location();
        let file = File::new(FileBackend::new_direct(location), FileFlags::READ);

        // Rendezvous inside the write, while six bytes are staged but no
        // progress is committed. A racing read must start at the accepted prefix.
        std::thread::scope(|scope| {
            let (tx, rx) = std::sync::mpsc::sync_channel(0);
            let mut accepted = [0; 3];
            let progress = file.transfer_chunk::<VfsError>(None, &mut [0; 6], |bytes, _| {
                let shared = &file;
                scope.spawn(move || {
                    let locked = shared.position.as_ref().unwrap().try_lock().is_none();
                    tx.send(locked).unwrap();
                    let mut next = [0; 2];
                    assert_eq!(shared.read(&mut next[..]).unwrap(), 2);
                    assert_eq!(&next, b"de");
                });
                assert!(rx.recv().unwrap());
                accepted.copy_from_slice(&bytes[..3]);
                Ok(accepted.len())
            });
            assert_eq!(progress.unwrap(), (6, 3));
            assert_eq!(&accepted, b"abc");
        });
        assert_eq!(file.position(), Some(5));
    }

    #[test]
    fn direct_read_preserves_progress_before_a_later_error() {
        let mut node = MetadataTrackingTestFile::fixture(true);
        node.read_record_size = Some(32);
        let location = node.into_location();
        let file = File::new(FileBackend::new_direct(location), FileFlags::READ);

        // A first-record error must remain an error and leave the cursor intact.
        let mut small = [b'?'; 16];
        assert_eq!(file.read(&mut small[..]), Err(ax_io::Error::InvalidInput));
        assert_eq!(small, [b'?'; 16]);

        // Two records fit; failure on the third must report completed bytes.
        let mut buffer = [b'?'; 80];
        assert_eq!(file.read(&mut buffer[..]).unwrap(), 64);
        assert_eq!(&buffer[..32], &[b'A'; 32]);
        assert_eq!(&buffer[32..64], &[b'B'; 32]);
        assert_eq!(&buffer[64..], &[b'?'; 16]);
        let mut last = [0; 32];
        assert_eq!(file.read(&mut last[..]).unwrap(), 32);
        assert_eq!(last, [b'C'; 32]);
        assert_eq!(file.read(&mut last[..]).unwrap(), 0);
    }

    #[cfg(feature = "vfs")]
    #[test]
    fn packet_append_rejects_a_complete_invalid_record_without_committing_its_prefix() {
        let mut node = MetadataTrackingTestFile::fixture(false);
        node.packet_record = Some(Arc::new(std::sync::Mutex::new(vec![3])));
        let location = node.into_location();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .append(true)
            .open_loc(location)
            .unwrap()
            .into_file()
            .unwrap();
        assert!(matches!(file.backend().unwrap(), FileBackend::Direct(_)));
        let mut invalid = vec![9; ax_io::DEFAULT_BUF_SIZE + 128];
        *invalid.last_mut().unwrap() = 0xff;
        let mut input = &invalid[..];
        assert!(matches!(
            file.write(&mut input),
            Err(ax_io::Error::InvalidInput)
        ));
        let mut byte = [0];
        assert_eq!(file.read_at(&mut byte[..], 0).unwrap(), 1);
        assert_eq!(byte, [3]);

        let payload = vec![7; invalid.len()];
        let mut input = &payload[..];
        assert_eq!(file.write(&mut input).unwrap(), payload.len());
        let mut actual = vec![0; payload.len()];
        assert_eq!(file.read_at(&mut actual[..], 0).unwrap(), payload.len());
        assert_eq!(actual, payload);
        assert!(matches!(
            file.write_at(&invalid[..], 0),
            Err(VfsError::InvalidInput)
        ));
        assert_eq!(file.read_at(&mut actual[..], 0).unwrap(), payload.len());
        assert_eq!(actual, payload);
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum RaceTrigger {
        OnClearUpdate,
        OnClearRead,
    }

    struct Checkpoint {
        ready: std::sync::Mutex<bool>,
        cv: std::sync::Condvar,
    }

    impl Checkpoint {
        fn new() -> Self {
            Self {
                ready: std::sync::Mutex::new(false),
                cv: std::sync::Condvar::new(),
            }
        }

        fn signal(&self) {
            let mut ready = self.ready.lock().unwrap();
            *ready = true;
            self.cv.notify_all();
        }

        fn wait(&self) {
            let mut ready = self.ready.lock().unwrap();
            while !*ready {
                ready = self.cv.wait(ready).unwrap();
            }
        }
    }

    struct RaceScript {
        trigger: RaceTrigger,
        racing_mode: NodePermission,
        racing_event: &'static str,
        location: Location,
        events: std::sync::Mutex<alloc::vec::Vec<&'static str>>,
        lock_held: std::sync::Mutex<Option<bool>>,
        fired: core::sync::atomic::AtomicBool,
        checkpoint: Checkpoint,
        join: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
    }

    impl RaceScript {
        fn new(
            trigger: RaceTrigger,
            racing_mode: NodePermission,
            racing_event: &'static str,
            location: Location,
        ) -> Arc<Self> {
            Arc::new(Self {
                trigger,
                racing_mode,
                racing_event,
                location,
                events: std::sync::Mutex::new(alloc::vec::Vec::new()),
                lock_held: std::sync::Mutex::new(None),
                fired: core::sync::atomic::AtomicBool::new(false),
                checkpoint: Checkpoint::new(),
                join: std::sync::Mutex::new(None),
            })
        }

        fn fire(self: &Arc<Self>) {
            if self.fired.swap(true, Ordering::AcqRel) {
                return;
            }
            let bg = Arc::clone(self);
            let handle = std::thread::spawn(move || {
                let held = bg.location.inode_lock().try_lock().is_none();
                *bg.lock_held.lock().unwrap() = Some(held);
                if held {
                    // Thread A holds InodeLock. Signal A to proceed to the backing
                    // write and release InodeLock while B blocks on InodeLock.
                    bg.checkpoint.signal();
                    bg.location
                        .update_metadata(MetadataUpdate {
                            mode: Some(bg.racing_mode),
                            ..Default::default()
                        })
                        .unwrap();
                    bg.events.lock().unwrap().push(bg.racing_event);
                } else {
                    // Without InodeLock, B applies its metadata update before A
                    // resumes so the unfixed race reproduces deterministically.
                    bg.location
                        .update_metadata(MetadataUpdate {
                            mode: Some(bg.racing_mode),
                            ..Default::default()
                        })
                        .unwrap();
                    bg.events.lock().unwrap().push(bg.racing_event);
                    bg.checkpoint.signal();
                }
            });
            *self.join.lock().unwrap() = Some(handle);
            self.checkpoint.wait();
        }

        fn finish(&self) {
            self.join
                .lock()
                .unwrap()
                .take()
                .expect("race script should have fired")
                .join()
                .unwrap();
        }
    }

    struct PrivClearingTestFile {
        filesystem: TestFilesystem,
        mode: std::sync::Mutex<NodePermission>,
        data: std::sync::Mutex<alloc::vec::Vec<u8>>,
        fail_metadata: std::sync::Mutex<Option<VfsError>>,
        fail_update_metadata: std::sync::Mutex<Option<VfsError>>,
        fail_mtime_update: std::sync::Mutex<Option<VfsError>>,
        fail_sync: std::sync::Mutex<Option<VfsError>>,
        allow_range_ops: core::sync::atomic::AtomicBool,
        reject_nonzero_set_len: core::sync::atomic::AtomicBool,
        packet: core::sync::atomic::AtomicBool,
        writeback_policy: WritebackPolicy,
        backing_writes: AtomicUsize,
        mtime_updates: AtomicUsize,
        mode_seen_on_backing_write: std::sync::Mutex<Option<NodePermission>>,
        race: std::sync::Mutex<Option<Arc<RaceScript>>>,
        lock_held_on_backing_write: std::sync::Mutex<Option<bool>>,
    }

    impl PrivClearingTestFile {
        fn new(
            filesystem: TestFilesystem,
            mode: NodePermission,
            data: &[u8],
            writeback_policy: WritebackPolicy,
        ) -> Self {
            Self {
                filesystem,
                mode: std::sync::Mutex::new(mode),
                data: std::sync::Mutex::new(data.to_vec()),
                fail_metadata: std::sync::Mutex::new(None),
                fail_update_metadata: std::sync::Mutex::new(None),
                fail_mtime_update: std::sync::Mutex::new(None),
                fail_sync: std::sync::Mutex::new(None),
                allow_range_ops: core::sync::atomic::AtomicBool::new(true),
                reject_nonzero_set_len: core::sync::atomic::AtomicBool::new(false),
                packet: core::sync::atomic::AtomicBool::new(false),
                writeback_policy,
                backing_writes: AtomicUsize::new(0),
                mtime_updates: AtomicUsize::new(0),
                mode_seen_on_backing_write: std::sync::Mutex::new(None),
                race: std::sync::Mutex::new(None),
                lock_held_on_backing_write: std::sync::Mutex::new(None),
            }
        }

        fn record_backing_write(&self) {
            self.backing_writes.fetch_add(1, Ordering::Relaxed);
            *self.mode_seen_on_backing_write.lock().unwrap() = Some(*self.mode.lock().unwrap());
            let race = self.race.lock().unwrap().clone();
            if let Some(race) = race {
                let held = race.location.inode_lock().try_lock().is_none();
                *self.lock_held_on_backing_write.lock().unwrap() = Some(held);
                race.events.lock().unwrap().push("backing_write");
            }
        }

        fn write_bytes_without_timestamps(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
            self.record_backing_write();
            let mut data = self.data.lock().unwrap();
            let offset = usize::try_from(offset).map_err(|_| VfsError::InvalidInput)?;
            let end = offset
                .checked_add(buf.len())
                .ok_or(VfsError::FileTooLarge)?;
            if data.len() < end {
                data.resize(end, 0);
            }
            data[offset..end].copy_from_slice(buf);
            Ok(buf.len())
        }
    }

    impl NodeOps for PrivClearingTestFile {
        fn inode(&self) -> u64 {
            2
        }

        fn metadata(&self) -> VfsResult<Metadata> {
            if let Some(err) = *self.fail_metadata.lock().unwrap() {
                return Err(err);
            }
            let mode = *self.mode.lock().unwrap();
            let size = self.data.lock().unwrap().len() as u64;
            let race = self.race.lock().unwrap().clone();
            if let Some(race) = race
                && race.trigger == RaceTrigger::OnClearRead
                && mode.intersects(NodePermission::SET_UID | NodePermission::SET_GID)
            {
                race.fire();
            }
            Ok(Metadata {
                device: 1,
                inode: self.inode(),
                nlink: 1,
                mode,
                node_type: NodeType::RegularFile,
                uid: 0,
                gid: 0,
                size,
                block_size: 4096,
                blocks: 1,
                rdev: DeviceId::default(),
                atime: Duration::ZERO,
                mtime: Duration::ZERO,
                ctime: Duration::ZERO,
            })
        }

        fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()> {
            if let Some(err) = *self.fail_update_metadata.lock().unwrap() {
                return Err(err);
            }
            if update.mtime.is_some()
                && let Some(err) = *self.fail_mtime_update.lock().unwrap()
            {
                return Err(err);
            }
            if update.mtime.is_some() {
                self.mtime_updates.fetch_add(1, Ordering::Relaxed);
            }
            if let Some(mode) = update.mode {
                *self.mode.lock().unwrap() = mode;
                let race = self.race.lock().unwrap().clone();
                if let Some(race) = race
                    && race.trigger == RaceTrigger::OnClearUpdate
                {
                    race.fire();
                }
            }
            Ok(())
        }

        fn len(&self) -> VfsResult<u64> {
            Ok(self.data.lock().unwrap().len() as u64)
        }

        fn filesystem(&self) -> &dyn FilesystemOps {
            &self.filesystem
        }

        fn sync(&self, _data_only: bool) -> VfsResult<()> {
            if let Some(err) = *self.fail_sync.lock().unwrap() {
                return Err(err);
            }
            Ok(())
        }

        fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
            self
        }

        fn flags(&self) -> NodeFlags {
            if self.packet.load(Ordering::Acquire) {
                NodeFlags::NON_CACHEABLE | NodeFlags::PACKET
            } else {
                NodeFlags::empty()
            }
        }

        fn writeback_policy(&self) -> VfsResult<WritebackPolicy> {
            Ok(self.writeback_policy)
        }
    }

    impl RegularFileOps for PrivClearingTestFile {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
            let data = self.data.lock().unwrap();
            let offset = usize::try_from(offset).map_err(|_| VfsError::InvalidInput)?;
            if offset >= data.len() {
                return Ok(0);
            }
            let count = (data.len() - offset).min(buf.len());
            buf[..count].copy_from_slice(&data[offset..offset + count]);
            Ok(count)
        }

        fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
            self.write_bytes_without_timestamps(buf, offset)
        }

        fn write_without_timestamps(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
            self.write_bytes_without_timestamps(buf, offset)
        }

        fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
            let offset = self.data.lock().unwrap().len() as u64;
            let written = self.write_bytes_without_timestamps(buf, offset)?;
            Ok((written, offset + written as u64))
        }

        fn validate_set_len(&self, len: u64) -> VfsResult<()> {
            if len != 0 && self.reject_nonzero_set_len.load(Ordering::Acquire) {
                Err(VfsError::InvalidInput)
            } else {
                Ok(())
            }
        }

        fn set_len(&self, len: u64) -> VfsResult<()> {
            self.validate_set_len(len)?;
            self.record_backing_write();
            let len = usize::try_from(len).map_err(|_| VfsError::FileTooLarge)?;
            self.data.lock().unwrap().resize(len, 0);
            Ok(())
        }

        fn validate_range_operation(
            &self,
            _offset: u64,
            _len: u64,
            _operation: FileRangeOperation,
        ) -> VfsResult<()> {
            if self.allow_range_ops.load(Ordering::Acquire) {
                Ok(())
            } else {
                Err(VfsError::OperationNotSupported)
            }
        }

        fn operate_range(
            &self,
            offset: u64,
            len: u64,
            operation: FileRangeOperation,
        ) -> VfsResult<()> {
            self.validate_range_operation(offset, len, operation)?;
            self.record_backing_write();
            Ok(())
        }
    }

    #[test]
    fn cached_modification_aborts_before_publishing_when_priv_clearing_fails() {
        let domain = axfs_ng_vfs::VfsDomain::new();
        let test_fs = TestFilesystem {
            domain: domain.clone(),
            readonly: false,
        };
        let filesystem = Filesystem::new(&domain, Arc::new(test_fs.clone()));
        let setid_mode = NodePermission::from_bits_truncate(0o6755);
        let node = Arc::new(PrivClearingTestFile::new(
            test_fs,
            setid_mode,
            b"original",
            axfs_ng_vfs::WritebackPolicy::SYNCHRONOUS,
        ));
        let location = Location::new(
            Mountpoint::new_root(&filesystem),
            DirEntry::new_file(FileNode::new(node.clone()), Reference::root()),
        );
        let cached = FileBackend::new_cached(location.clone()).unwrap();
        let file = File::new(cached.clone(), FileFlags::READ | FileFlags::WRITE);

        // Metadata read failure must abort before mutating cache or backing.
        *node.fail_metadata.lock().unwrap() = Some(VfsError::Io);
        assert_eq!(file.write_at(&b"X"[..], 0), Err(VfsError::Io));
        assert_eq!(file.set_len(0), Err(VfsError::Io));
        assert_eq!(
            file.operate_range(0, 4, FileRangeOperation::PunchHole),
            Err(VfsError::Io)
        );
        assert!(matches!(
            OpenOptions::new()
                .write(true)
                .truncate(true)
                .open_loc(location.clone()),
            Err(VfsError::Io)
        ));
        *node.fail_metadata.lock().unwrap() = None;

        // Privilege update failure must abort before mutating cache or synchronous backing.
        *node.fail_update_metadata.lock().unwrap() = Some(VfsError::Io);
        assert_eq!(file.write_at(&b"Y"[..], 0), Err(VfsError::Io));
        assert_eq!(
            file.write(&b"Z"[..]),
            Err(vfs_error_to_io_error(VfsError::Io))
        );
        let append_file = OpenOptions::new()
            .write(true)
            .append(true)
            .open_loc(location.clone())
            .unwrap()
            .into_file()
            .unwrap();
        assert_eq!(
            append_file.write(&b"A"[..]),
            Err(vfs_error_to_io_error(VfsError::Io))
        );
        assert_eq!(file.set_len(0), Err(VfsError::Io));
        assert_eq!(
            file.operate_range(0, 4, FileRangeOperation::PunchHole),
            Err(VfsError::Io)
        );
        assert!(matches!(
            OpenOptions::new()
                .write(true)
                .truncate(true)
                .open_loc(location.clone()),
            Err(VfsError::Io)
        ));
        assert_eq!(node.backing_writes.load(Ordering::Relaxed), 0);
        assert_eq!(&*node.data.lock().unwrap(), b"original");
        let mut buf = [0u8; 8];
        assert_eq!(file.read_at(&mut buf[..], 0).unwrap(), 8);
        assert_eq!(&buf, b"original");
        assert_eq!(node.mode.lock().unwrap().bits(), setid_mode.bits());
        *node.fail_update_metadata.lock().unwrap() = None;

        // Succeeding synchronous cached write clears setuid/setgid before writeback runs.
        assert_eq!(file.write_at(&b"N"[..], 0).unwrap(), 1);
        assert_eq!(node.backing_writes.load(Ordering::Relaxed), 1);
        let expected_mode = NodePermission::from_bits_truncate(0o0755);
        assert_eq!(
            node.mode_seen_on_backing_write
                .lock()
                .unwrap()
                .map(|m| m.bits()),
            Some(expected_mode.bits())
        );
        assert_eq!(node.mode.lock().unwrap().bits(), expected_mode.bits());
        assert_eq!(&*node.data.lock().unwrap(), b"Nriginal");
    }

    fn make_priv_race_fixture(
        _name: &'static str,
    ) -> (
        Arc<PrivClearingTestFile>,
        Location,
        File,
        crate::file::CachedFile,
    ) {
        let domain = axfs_ng_vfs::VfsDomain::new();
        let test_fs = TestFilesystem {
            domain: domain.clone(),
            readonly: false,
        };
        let filesystem = Filesystem::new(&domain, Arc::new(test_fs.clone()));
        let setid_mode = NodePermission::from_bits_truncate(0o6755);
        let node = Arc::new(PrivClearingTestFile::new(
            test_fs,
            setid_mode,
            b"original",
            WritebackPolicy::SYNCHRONOUS,
        ));
        let location = Location::new(
            Mountpoint::new_root(&filesystem),
            DirEntry::new_file(FileNode::new(node.clone()), Reference::root()),
        );
        let cached = crate::file::CachedFile::get_or_create(location.clone()).unwrap();
        let file = File::new(
            FileBackend::Cached(cached.clone()),
            FileFlags::READ | FileFlags::WRITE,
        );
        (node, location, file, cached)
    }

    fn run_window_a_race(
        name: &'static str,
        op: impl FnOnce(&Location, &File, &crate::file::CachedFile),
    ) {
        crate::os::memory::test_support::with_test_page_provider(true, |_| {
            let (node, location, file, cached) = make_priv_race_fixture(name);
            let setid_mode = NodePermission::from_bits_truncate(0o6755);
            let script = RaceScript::new(
                RaceTrigger::OnClearUpdate,
                setid_mode,
                "chmod_rearm",
                location.clone(),
            );
            *node.race.lock().unwrap() = Some(Arc::clone(&script));

            op(&location, &file, &cached);
            script.finish();

            assert_eq!(*script.lock_held.lock().unwrap(), Some(true));
            assert_eq!(*node.lock_held_on_backing_write.lock().unwrap(), Some(true));
            assert_eq!(
                node.mode_seen_on_backing_write
                    .lock()
                    .unwrap()
                    .map(|m| m.bits()),
                Some(0o0755)
            );
            let events = script.events.lock().unwrap().clone();
            let write_idx = events
                .iter()
                .position(|&e| e == "backing_write")
                .expect("backing_write event missing");
            let rearm_idx = events
                .iter()
                .position(|&e| e == "chmod_rearm")
                .expect("chmod_rearm event missing");
            assert!(
                write_idx < rearm_idx,
                "expected backing_write before chmod_rearm, got {events:?}"
            );
            assert_eq!(node.mode.lock().unwrap().bits(), setid_mode.bits());
        });
    }

    #[test]
    fn window_a_write_at_serializes_priv_clear_against_concurrent_chmod_rearm() {
        run_window_a_race("window-a-write-at", |_loc, file, _cached| {
            assert_eq!(file.write_at(&b"X"[..], 0).unwrap(), 1);
        });
    }

    #[test]
    fn window_a_set_len_serializes_priv_clear_against_concurrent_chmod_rearm() {
        run_window_a_race("window-a-set-len", |_loc, file, _cached| {
            file.set_len(0).unwrap();
        });
    }

    #[test]
    fn window_a_operate_range_serializes_priv_clear_against_concurrent_chmod_rearm() {
        run_window_a_race("window-a-operate-range", |_loc, file, _cached| {
            file.operate_range(0, 4, FileRangeOperation::PunchHole)
                .unwrap();
        });
    }

    #[test]
    fn window_a_append_serializes_priv_clear_against_concurrent_chmod_rearm() {
        run_window_a_race("window-a-append", |loc, _file, _cached| {
            let append_file = OpenOptions::new()
                .write(true)
                .append(true)
                .open_loc(loc.clone())
                .unwrap()
                .into_file()
                .unwrap();
            assert_eq!(append_file.write(&b"A"[..]).unwrap(), 1);
        });
    }

    #[test]
    fn window_a_o_trunc_serializes_priv_clear_against_concurrent_chmod_rearm() {
        run_window_a_race("window-a-o-trunc", |loc, _file, _cached| {
            OpenOptions::new()
                .write(true)
                .truncate(true)
                .open_loc(loc.clone())
                .unwrap();
        });
    }

    #[test]
    fn window_a_cached_operate_range_clearing_privs_serializes_against_chmod_rearm() {
        run_window_a_race("window-a-cached-punch", |_loc, _file, cached| {
            cached
                .operate_range_clearing_privs(0, 4, FileRangeOperation::PunchHole)
                .unwrap();
        });
    }

    #[test]
    fn window_b_write_at_does_not_clobber_concurrent_chmod_with_stale_rmw() {
        crate::os::memory::test_support::with_test_page_provider(true, |_| {
            let (node, location, file, _cached) = make_priv_race_fixture("window-b-write-at");
            let mode_b = NodePermission::from_bits_truncate(0o0640);
            let script = RaceScript::new(
                RaceTrigger::OnClearRead,
                mode_b,
                "chmod_b",
                location.clone(),
            );
            *node.race.lock().unwrap() = Some(Arc::clone(&script));

            assert_eq!(file.write_at(&b"X"[..], 0).unwrap(), 1);
            script.finish();

            assert_eq!(*script.lock_held.lock().unwrap(), Some(true));
            assert_eq!(*node.lock_held_on_backing_write.lock().unwrap(), Some(true));
            let events = script.events.lock().unwrap().clone();
            let write_idx = events
                .iter()
                .position(|&e| e == "backing_write")
                .expect("backing_write event missing");
            let chmod_idx = events
                .iter()
                .position(|&e| e == "chmod_b")
                .expect("chmod_b event missing");
            assert!(
                write_idx < chmod_idx,
                "expected backing_write before chmod_b, got {events:?}"
            );
            assert_eq!(node.mode.lock().unwrap().bits(), mode_b.bits());
        });
    }

    #[test]
    fn cached_sync_failure_still_updates_mtime_while_priv_clear_failure_does_not() {
        crate::os::memory::test_support::with_test_page_provider(true, |_| {
            let (node, location, file, _cached) = make_priv_race_fixture("sync-failure-mtime");
            let append_file = OpenOptions::new()
                .write(true)
                .append(true)
                .open_loc(location)
                .unwrap()
                .into_file()
                .unwrap();

            // Privilege clearing failure aborts before touching mtime or cache.
            *node.fail_update_metadata.lock().unwrap() = Some(VfsError::Io);
            assert_eq!(file.write_at(&b"P"[..], 0), Err(VfsError::Io));
            assert_eq!(
                append_file.write(&b"Q"[..]),
                Err(vfs_error_to_io_error(VfsError::Io))
            );
            assert_eq!(node.mtime_updates.load(Ordering::Relaxed), 0);
            *node.fail_update_metadata.lock().unwrap() = None;

            // Synchronous writeback sync(false) failure still leaves cached data
            // and mtime updated on both write_at and O_APPEND write paths.
            *node.fail_sync.lock().unwrap() = Some(VfsError::Io);
            assert_eq!(file.write_at(&b"X"[..], 0), Err(VfsError::Io));
            assert_eq!(node.mtime_updates.load(Ordering::Relaxed), 1);
            let mut buf = [0u8; 8];
            assert_eq!(file.read_at(&mut buf[..], 0).unwrap(), 8);
            assert_eq!(&buf, b"Xriginal");

            assert_eq!(
                append_file.write(&b"!"[..]),
                Err(vfs_error_to_io_error(VfsError::Io))
            );
            assert_eq!(node.mtime_updates.load(Ordering::Relaxed), 2);
            let mut extended = [0u8; 9];
            assert_eq!(file.read_at(&mut extended[..], 0).unwrap(), 9);
            assert_eq!(&extended, b"Xriginal!");
        });
    }

    #[test]
    fn cached_multipage_write_source_error_after_first_page_updates_mtime() {
        struct FailAfterFirstPageReader {
            remaining: usize,
            first_page_len: usize,
            first_page_done: bool,
            fill: u8,
        }

        impl ax_io::IoBuf for FailAfterFirstPageReader {
            fn remaining(&self) -> usize {
                self.remaining
            }
        }

        impl ax_io::Read for FailAfterFirstPageReader {
            fn read(&mut self, buf: &mut [u8]) -> ax_io::Result<usize> {
                if self.first_page_done {
                    return Err(vfs_error_to_io_error(VfsError::Io));
                }
                let n = buf.len().min(self.first_page_len);
                buf[..n].fill(self.fill);
                self.remaining -= n;
                self.first_page_done = true;
                Ok(n)
            }
        }

        crate::os::memory::test_support::with_test_page_provider(true, |_| {
            let page_size = 4096;
            let domain = axfs_ng_vfs::VfsDomain::new();
            let test_fs = TestFilesystem {
                domain: domain.clone(),
                readonly: false,
            };
            let filesystem = Filesystem::new(&domain, Arc::new(test_fs.clone()));
            let node = Arc::new(PrivClearingTestFile::new(
                test_fs,
                NodePermission::from_bits_truncate(0o0644),
                &[],
                WritebackPolicy::default(),
            ));
            let location = Location::new(
                Mountpoint::new_root(&filesystem),
                DirEntry::new_file(FileNode::new(node.clone()), Reference::root()),
            );
            let cached = FileBackend::new_cached(location.clone()).unwrap();
            let file = File::new(cached, FileFlags::READ | FileFlags::WRITE);
            let append_file = OpenOptions::new()
                .write(true)
                .append(true)
                .open_loc(location)
                .unwrap()
                .into_file()
                .unwrap();

            // Multi-page write_at fails while reading page 2 after writing page 1.
            let src = FailAfterFirstPageReader {
                remaining: page_size * 2,
                first_page_len: page_size,
                first_page_done: false,
                fill: 0x3a,
            };
            assert_eq!(file.write_at(src, 0), Err(VfsError::Io));
            assert_eq!(node.mtime_updates.load(Ordering::Relaxed), 1);

            // Multi-page O_APPEND write fails while reading page 2 after writing page 1.
            let append_src = FailAfterFirstPageReader {
                remaining: page_size * 2,
                first_page_len: page_size,
                first_page_done: false,
                fill: 0x5c,
            };
            assert_eq!(
                append_file.write(append_src),
                Err(vfs_error_to_io_error(VfsError::Io))
            );
            assert_eq!(node.mtime_updates.load(Ordering::Relaxed), 2);
        });
    }

    fn make_mtime_test_location() -> (Arc<PrivClearingTestFile>, Location) {
        let domain = axfs_ng_vfs::VfsDomain::new();
        let test_fs = TestFilesystem {
            domain: domain.clone(),
            readonly: false,
        };
        let filesystem = Filesystem::new(&domain, Arc::new(test_fs.clone()));
        let node = Arc::new(PrivClearingTestFile::new(
            test_fs,
            NodePermission::from_bits_truncate(0o0644),
            b"original",
            WritebackPolicy::SYNCHRONOUS,
        ));
        let location = Location::new(
            Mountpoint::new_root(&filesystem),
            DirEntry::new_file(FileNode::new(node.clone()), Reference::root()),
        );
        (node, location)
    }

    fn assert_write_aborts_on_mtime_failure(
        node: &PrivClearingTestFile,
        file: &File,
        append_file: &File,
    ) {
        *node.fail_update_metadata.lock().unwrap() = Some(VfsError::Io);
        assert_eq!(file.write_at(&b"Y"[..], 0), Err(VfsError::Io));
        assert_eq!(
            file.write(&b"Z"[..]),
            Err(vfs_error_to_io_error(VfsError::Io))
        );
        assert_eq!(
            append_file.write(&b"A"[..]),
            Err(vfs_error_to_io_error(VfsError::Io))
        );

        assert_eq!(node.backing_writes.load(Ordering::Relaxed), 0);
        assert_eq!(node.mtime_updates.load(Ordering::Relaxed), 0);
        assert_eq!(&*node.data.lock().unwrap(), b"original");
        let mut buf = [0u8; 8];
        assert_eq!(file.read_at(&mut buf[..], 0).unwrap(), 8);
        assert_eq!(&buf, b"original");
        let mut cursor = file;
        assert_eq!(cursor.seek(SeekFrom::Current(0)).unwrap(), 0);
    }

    #[test]
    fn write_aborts_without_modifying_data_when_mtime_update_fails() {
        // Cached path with synchronous writeback.
        crate::os::memory::test_support::with_test_page_provider(true, |_| {
            let (node, location) = make_mtime_test_location();
            let cached = FileBackend::new_cached(location.clone()).unwrap();
            let file = File::new(cached, FileFlags::READ | FileFlags::WRITE);
            let append_file = OpenOptions::new()
                .write(true)
                .append(true)
                .open_loc(location)
                .unwrap()
                .into_file()
                .unwrap();
            assert_write_aborts_on_mtime_failure(&node, &file, &append_file);
        });

        // Direct path.
        let (node, location) = make_mtime_test_location();
        let direct = FileBackend::new_direct(location.clone());
        let file = File::new(direct, FileFlags::READ | FileFlags::WRITE);
        let append_file = OpenOptions::new()
            .write(true)
            .direct(true)
            .append(true)
            .open_loc(location)
            .unwrap()
            .into_file()
            .unwrap();
        assert_write_aborts_on_mtime_failure(&node, &file, &append_file);
    }

    #[test]
    fn metadata_mutations_propagate_mtime_update_failure() {
        crate::os::memory::test_support::with_test_page_provider(true, |_| {
            let (node, location) = make_mtime_test_location();
            let cached = crate::file::CachedFile::get_or_create(location.clone()).unwrap();
            let file = File::new(
                FileBackend::Cached(cached.clone()),
                FileFlags::READ | FileFlags::WRITE,
            );

            *node.fail_update_metadata.lock().unwrap() = Some(VfsError::Io);
            assert_eq!(file.set_len(0), Err(VfsError::Io));
            assert_eq!(file.set_len(16), Err(VfsError::Io));
            assert_eq!(
                file.operate_range(0, 4, FileRangeOperation::PunchHole),
                Err(VfsError::Io)
            );
            assert_eq!(
                cached.operate_range_clearing_privs(0, 4, FileRangeOperation::PunchHole),
                Err(VfsError::Io)
            );
            assert!(matches!(
                OpenOptions::new()
                    .write(true)
                    .truncate(true)
                    .open_loc(location.clone()),
                Err(VfsError::Io)
            ));

            assert_eq!(node.backing_writes.load(Ordering::Relaxed), 0);
            assert_eq!(node.mtime_updates.load(Ordering::Relaxed), 0);
            assert_eq!(&*node.data.lock().unwrap(), b"original");
            assert_eq!(node.len().unwrap(), 8);
            assert_eq!(file.backend().unwrap().len().unwrap(), 8);
            assert_eq!(cached.len(), 8);
            let mut buf = [0u8; 8];
            assert_eq!(cached.read_at(&mut buf[..], 0).unwrap(), 8);
            assert_eq!(&buf, b"original");
        });

        // Direct path must also abort before mutating data or length.
        let (node, location) = make_mtime_test_location();
        let file = File::new(
            FileBackend::new_direct(location.clone()),
            FileFlags::READ | FileFlags::WRITE,
        );
        *node.fail_update_metadata.lock().unwrap() = Some(VfsError::Io);
        assert_eq!(file.set_len(0), Err(VfsError::Io));
        assert_eq!(file.set_len(16), Err(VfsError::Io));
        assert_eq!(
            file.operate_range(0, 4, FileRangeOperation::PunchHole),
            Err(VfsError::Io)
        );
        assert!(matches!(
            OpenOptions::new()
                .write(true)
                .direct(true)
                .truncate(true)
                .open_loc(location),
            Err(VfsError::Io)
        ));
        assert_eq!(node.backing_writes.load(Ordering::Relaxed), 0);
        assert_eq!(node.mtime_updates.load(Ordering::Relaxed), 0);
        assert_eq!(&*node.data.lock().unwrap(), b"original");
        assert_eq!(node.len().unwrap(), 8);
        assert_eq!(file.backend().unwrap().len().unwrap(), 8);
    }

    #[test]
    fn setid_and_mtime_update_failure_leaves_setid_bits_and_data_intact() {
        let setid_mode = NodePermission::from_bits_truncate(0o6755);

        // Cached path (including O_APPEND).
        crate::os::memory::test_support::with_test_page_provider(true, |_| {
            let (node, location, file, cached) = make_priv_race_fixture("setid-mtime-atomic");
            let append_file = OpenOptions::new()
                .write(true)
                .append(true)
                .open_loc(location.clone())
                .unwrap()
                .into_file()
                .unwrap();

            *node.fail_mtime_update.lock().unwrap() = Some(VfsError::Io);
            assert_eq!(file.write_at(&b"X"[..], 0), Err(VfsError::Io));
            assert_eq!(
                append_file.write(&b"A"[..]),
                Err(vfs_error_to_io_error(VfsError::Io))
            );
            assert_eq!(append_file.append_at_end(&b"B"[..]), Err(VfsError::Io));
            assert_eq!(file.set_len(0), Err(VfsError::Io));
            assert_eq!(file.set_len(16), Err(VfsError::Io));
            assert_eq!(
                file.operate_range(0, 4, FileRangeOperation::PunchHole),
                Err(VfsError::Io)
            );
            assert_eq!(
                cached.operate_range_clearing_privs(0, 4, FileRangeOperation::PunchHole),
                Err(VfsError::Io)
            );
            assert!(matches!(
                OpenOptions::new()
                    .write(true)
                    .truncate(true)
                    .open_loc(location),
                Err(VfsError::Io)
            ));

            assert_eq!(node.mode.lock().unwrap().bits(), setid_mode.bits());
            assert_eq!(node.mtime_updates.load(Ordering::Relaxed), 0);
            assert_eq!(node.backing_writes.load(Ordering::Relaxed), 0);
            assert_eq!(&*node.data.lock().unwrap(), b"original");
            assert_eq!(node.len().unwrap(), 8);
            assert_eq!(cached.len(), 8);
            let mut buf = [0u8; 8];
            assert_eq!(cached.read_at(&mut buf[..], 0).unwrap(), 8);
            assert_eq!(&buf, b"original");
        });

        // Direct path (including O_APPEND).
        let domain = axfs_ng_vfs::VfsDomain::new();
        let test_fs = TestFilesystem {
            domain: domain.clone(),
            readonly: false,
        };
        let filesystem = Filesystem::new(&domain, Arc::new(test_fs.clone()));
        let node = Arc::new(PrivClearingTestFile::new(
            test_fs,
            setid_mode,
            b"original",
            WritebackPolicy::SYNCHRONOUS,
        ));
        let location = Location::new(
            Mountpoint::new_root(&filesystem),
            DirEntry::new_file(FileNode::new(node.clone()), Reference::root()),
        );
        let direct_file = File::new(
            FileBackend::new_direct(location.clone()),
            FileFlags::READ | FileFlags::WRITE,
        );
        let direct_append = OpenOptions::new()
            .write(true)
            .direct(true)
            .append(true)
            .open_loc(location.clone())
            .unwrap()
            .into_file()
            .unwrap();

        *node.fail_mtime_update.lock().unwrap() = Some(VfsError::Io);
        assert_eq!(direct_file.write_at(&b"X"[..], 0), Err(VfsError::Io));
        assert_eq!(
            direct_append.write(&b"A"[..]),
            Err(vfs_error_to_io_error(VfsError::Io))
        );
        assert_eq!(direct_append.append_at_end(&b"B"[..]), Err(VfsError::Io));
        assert_eq!(direct_file.set_len(0), Err(VfsError::Io));
        assert_eq!(direct_file.set_len(16), Err(VfsError::Io));
        assert_eq!(
            direct_file.operate_range(0, 4, FileRangeOperation::PunchHole),
            Err(VfsError::Io)
        );
        assert!(matches!(
            OpenOptions::new()
                .write(true)
                .direct(true)
                .truncate(true)
                .open_loc(location),
            Err(VfsError::Io)
        ));

        assert_eq!(node.mode.lock().unwrap().bits(), setid_mode.bits());
        assert_eq!(node.mtime_updates.load(Ordering::Relaxed), 0);
        assert_eq!(node.backing_writes.load(Ordering::Relaxed), 0);
        assert_eq!(&*node.data.lock().unwrap(), b"original");
        assert_eq!(node.len().unwrap(), 8);
    }

    #[test]
    fn invalid_and_unsupported_operations_have_no_metadata_side_effects() {
        struct UnsupportedSetLenIo;

        impl OpenedFileIo for UnsupportedSetLenIo {
            fn len(&self) -> VfsResult<u64> {
                Ok(8)
            }

            fn flags(&self) -> NodeFlags {
                NodeFlags::empty()
            }

            fn read_at(&self, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
                Ok(0)
            }

            fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
                Ok(0)
            }

            fn sync(&self, _data_only: bool) -> VfsResult<()> {
                Ok(())
            }
        }

        struct PacketOpenedIo;

        impl OpenedFileIo for PacketOpenedIo {
            fn len(&self) -> VfsResult<u64> {
                Ok(8)
            }

            fn flags(&self) -> NodeFlags {
                NodeFlags::NON_CACHEABLE | NodeFlags::PACKET
            }

            fn read_at(&self, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
                Ok(0)
            }

            fn write_at(&self, buf: &[u8], _offset: u64) -> VfsResult<usize> {
                Ok(buf.len())
            }

            fn supports_append(&self) -> bool {
                true
            }

            fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
                Ok((buf.len(), buf.len() as u64))
            }

            fn sync(&self, _data_only: bool) -> VfsResult<()> {
                Ok(())
            }
        }

        struct ZeroOnlySetLenIo;

        impl OpenedFileIo for ZeroOnlySetLenIo {
            fn len(&self) -> VfsResult<u64> {
                Ok(8)
            }

            fn flags(&self) -> NodeFlags {
                NodeFlags::NON_CACHEABLE
            }

            fn read_at(&self, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
                Ok(0)
            }

            fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
                Ok(0)
            }

            fn supports_set_len(&self) -> bool {
                true
            }

            fn validate_set_len(&self, len: u64) -> VfsResult<()> {
                if len == 0 {
                    Ok(())
                } else {
                    Err(VfsError::InvalidInput)
                }
            }

            fn set_len(&self, len: u64) -> VfsResult<()> {
                self.validate_set_len(len)
            }

            fn sync(&self, _data_only: bool) -> VfsResult<()> {
                Ok(())
            }
        }

        crate::os::memory::test_support::with_test_page_provider(true, |_| {
            let (node, location, file, cached) = make_priv_race_fixture("no-side-effect-errors");
            let setid_mode = NodePermission::from_bits_truncate(0o6755);
            let direct_file = File::new(
                FileBackend::new_direct(location.clone()),
                FileFlags::READ | FileFlags::WRITE,
            );
            let opened_file = File::new(
                FileBackend::new_direct(location.clone()),
                FileFlags::READ | FileFlags::WRITE,
            )
            .bind_opened_io(Arc::new(UnsupportedSetLenIo));
            let zero_only_opened_file = File::new(
                FileBackend::new_direct(location.clone()),
                FileFlags::READ | FileFlags::WRITE,
            )
            .bind_opened_io(Arc::new(ZeroOnlySetLenIo));
            let opened_packet_file = File::new(
                FileBackend::new_direct(location),
                FileFlags::READ | FileFlags::WRITE,
            )
            .bind_opened_io(Arc::new(PacketOpenedIo));

            // Invalid zero-length and out-of-bounds shifted range operations.
            assert_eq!(
                file.operate_range(0, 0, FileRangeOperation::PunchHole),
                Err(VfsError::InvalidInput)
            );
            assert_eq!(
                cached.operate_range_clearing_privs(0, 0, FileRangeOperation::PunchHole),
                Err(VfsError::InvalidInput)
            );
            assert_eq!(
                file.operate_range(4, 4, FileRangeOperation::CollapseRange),
                Err(VfsError::InvalidInput)
            );
            assert_eq!(
                cached.operate_range_clearing_privs(4, 4, FileRangeOperation::CollapseRange),
                Err(VfsError::InvalidInput)
            );
            assert_eq!(
                direct_file.operate_range(4, 4, FileRangeOperation::CollapseRange),
                Err(VfsError::InvalidInput)
            );
            assert_eq!(
                file.operate_range(8, 4, FileRangeOperation::InsertRange),
                Err(VfsError::InvalidInput)
            );
            assert_eq!(
                file.operate_range(0, u64::MAX, FileRangeOperation::InsertRange),
                Err(VfsError::FileTooLarge)
            );
            assert_eq!(
                direct_file.operate_range(8, 4, FileRangeOperation::InsertRange),
                Err(VfsError::InvalidInput)
            );
            assert_eq!(
                direct_file.operate_range(0, u64::MAX, FileRangeOperation::InsertRange),
                Err(VfsError::FileTooLarge)
            );

            // Backend that rejects validate_range_operation().
            node.allow_range_ops.store(false, Ordering::Release);
            assert_eq!(
                file.operate_range(0, 4, FileRangeOperation::PunchHole),
                Err(VfsError::OperationNotSupported)
            );
            assert_eq!(
                cached.operate_range_clearing_privs(0, 4, FileRangeOperation::PunchHole),
                Err(VfsError::OperationNotSupported)
            );
            assert_eq!(
                direct_file.operate_range(0, 4, FileRangeOperation::PunchHole),
                Err(VfsError::OperationNotSupported)
            );

            // Backends whose validate_set_len rejects non-zero truncation.
            node.reject_nonzero_set_len.store(true, Ordering::Release);
            assert_eq!(file.set_len(4), Err(VfsError::InvalidInput));
            assert_eq!(direct_file.set_len(4), Err(VfsError::InvalidInput));
            assert_eq!(
                zero_only_opened_file.set_len(4),
                Err(VfsError::InvalidInput)
            );
            node.reject_nonzero_set_len.store(false, Ordering::Release);

            // OpenedFileIo without set_len, append, or range operation support.
            assert_eq!(opened_file.set_len(0), Err(VfsError::InvalidInput));
            assert_eq!(
                opened_file.append_at_end(&b"x"[..]),
                Err(VfsError::InvalidInput)
            );
            assert_eq!(
                opened_file.operate_range(0, 4, FileRangeOperation::PunchHole),
                Err(VfsError::OperationNotSupported)
            );

            // Oversized PACKET writes (> MAX_PACKET_RECORD) on Direct and Opened.
            let oversized = alloc::vec![0u8; MAX_PACKET_RECORD + 1];
            node.packet.store(true, Ordering::Release);
            assert_eq!(
                direct_file.write_at(&oversized[..], 0),
                Err(VfsError::InvalidInput)
            );
            assert_eq!(
                direct_file.append_at_end(&oversized[..]),
                Err(VfsError::InvalidInput)
            );
            node.packet.store(false, Ordering::Release);
            assert_eq!(
                opened_packet_file.write_at(&oversized[..], 0),
                Err(VfsError::InvalidInput)
            );
            assert_eq!(
                opened_packet_file.append_at_end(&oversized[..]),
                Err(VfsError::InvalidInput)
            );

            assert_eq!(node.mode.lock().unwrap().bits(), setid_mode.bits());
            assert_eq!(node.mtime_updates.load(Ordering::Relaxed), 0);
            assert_eq!(node.backing_writes.load(Ordering::Relaxed), 0);
            assert_eq!(&*node.data.lock().unwrap(), b"original");
            assert_eq!(node.len().unwrap(), 8);
            assert_eq!(cached.len(), 8);
            let mut buf = [0u8; 8];
            assert_eq!(cached.read_at(&mut buf[..], 0).unwrap(), 8);
            assert_eq!(&buf, b"original");
        });
    }

    #[test]
    fn prepare_file_write_locked_respects_override_matrix_and_aborts_on_error() {
        struct OverrideMatrixTestFile {
            filesystem: TestFilesystem,
            mode: std::sync::Mutex<NodePermission>,
            clear_privs_result: VfsResult<bool>,
            write_timestamps_override: bool,
            updates: std::sync::Mutex<alloc::vec::Vec<(Option<NodePermission>, Option<Duration>)>>,
        }

        impl NodeOps for OverrideMatrixTestFile {
            fn inode(&self) -> u64 {
                3
            }

            fn metadata(&self) -> VfsResult<Metadata> {
                Ok(Metadata {
                    device: 1,
                    inode: self.inode(),
                    nlink: 1,
                    mode: *self.mode.lock().unwrap(),
                    node_type: NodeType::RegularFile,
                    uid: 0,
                    gid: 0,
                    size: 0,
                    block_size: 4096,
                    blocks: 0,
                    rdev: DeviceId::default(),
                    atime: Duration::ZERO,
                    mtime: Duration::ZERO,
                    ctime: Duration::ZERO,
                })
            }

            fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()> {
                if let Some(mode) = update.mode {
                    *self.mode.lock().unwrap() = mode;
                }
                self.updates
                    .lock()
                    .unwrap()
                    .push((update.mode, update.mtime));
                Ok(())
            }

            fn filesystem(&self) -> &dyn FilesystemOps {
                &self.filesystem
            }

            fn sync(&self, _data_only: bool) -> VfsResult<()> {
                Ok(())
            }

            fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
                self
            }

            fn flags(&self) -> NodeFlags {
                NodeFlags::empty()
            }

            fn clear_privs_override(&self) -> VfsResult<bool> {
                self.clear_privs_result
            }

            fn write_timestamps_override(&self) -> bool {
                self.write_timestamps_override
            }
        }

        impl RegularFileOps for OverrideMatrixTestFile {
            fn read_at(&self, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
                Ok(0)
            }

            fn write_at(&self, buf: &[u8], _offset: u64) -> VfsResult<usize> {
                Ok(buf.len())
            }

            fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
                Ok((buf.len(), buf.len() as u64))
            }

            fn set_len(&self, _len: u64) -> VfsResult<()> {
                Ok(())
            }
        }

        let run_case = |clear_privs_result: VfsResult<bool>, write_timestamps_override: bool| {
            let domain = axfs_ng_vfs::VfsDomain::new();
            let test_fs = TestFilesystem {
                domain: domain.clone(),
                readonly: false,
            };
            let filesystem = Filesystem::new(&domain, Arc::new(test_fs.clone()));
            let setid_mode = NodePermission::from_bits_truncate(0o6755);
            let node = Arc::new(OverrideMatrixTestFile {
                filesystem: test_fs,
                mode: std::sync::Mutex::new(setid_mode),
                clear_privs_result,
                write_timestamps_override,
                updates: std::sync::Mutex::new(alloc::vec::Vec::new()),
            });
            let location = Location::new(
                Mountpoint::new_root(&filesystem),
                DirEntry::new_file(FileNode::new(node.clone()), Reference::root()),
            );
            let result = location
                .with_inode_lock(|guard| prepare_file_write_locked(&location, guard, false));
            let final_mode = *node.mode.lock().unwrap();
            let updates = node.updates.lock().unwrap().clone();
            (result, final_mode, updates)
        };

        let setid_mode = NodePermission::from_bits_truncate(0o6755);
        let cleared_mode = NodePermission::from_bits_truncate(0o0755);

        // (false, false): clears set-id bits and updates mtime in one update.
        let (res, mode, updates) = run_case(Ok(false), false);
        assert_eq!(res, Ok(()));
        assert_eq!(mode.bits(), cleared_mode.bits());
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].0.map(|m| m.bits()), Some(cleared_mode.bits()));
        assert!(updates[0].1.is_some());

        // (false, true): clears set-id bits only, skips mtime update.
        let (res, mode, updates) = run_case(Ok(false), true);
        assert_eq!(res, Ok(()));
        assert_eq!(mode.bits(), cleared_mode.bits());
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].0.map(|m| m.bits()), Some(cleared_mode.bits()));
        assert!(updates[0].1.is_none());

        // (true, false): skips set-id clearing, updates mtime only.
        let (res, mode, updates) = run_case(Ok(true), false);
        assert_eq!(res, Ok(()));
        assert_eq!(mode.bits(), setid_mode.bits());
        assert_eq!(updates.len(), 1);
        assert!(updates[0].0.is_none());
        assert!(updates[0].1.is_some());

        // (true, true): skips both set-id clearing and mtime update.
        let (res, mode, updates) = run_case(Ok(true), true);
        assert_eq!(res, Ok(()));
        assert_eq!(mode.bits(), setid_mode.bits());
        assert!(updates.is_empty());

        // clear_privs_override() == Err(_): aborts early without touching mtime.
        let (res, mode, updates) = run_case(Err(VfsError::Io), false);
        assert_eq!(res, Err(VfsError::Io));
        assert_eq!(mode.bits(), setid_mode.bits());
        assert!(updates.is_empty());
    }

    #[test]
    fn explicit_preserve_privs_false_clears_setid_even_when_exemption_hook_is_true() {
        std::thread_local! {
            static TEST_SETID_EXEMPTION: core::cell::Cell<bool> =
                const { core::cell::Cell::new(false) };
        }

        fn test_setid_exemption_checker() -> bool {
            TEST_SETID_EXEMPTION.with(core::cell::Cell::get)
        }

        struct SetidExemptionGuard;

        impl Drop for SetidExemptionGuard {
            fn drop(&mut self) {
                TEST_SETID_EXEMPTION.with(|flag| flag.set(false));
            }
        }

        crate::os::set_setid_exemption_checker(test_setid_exemption_checker);
        TEST_SETID_EXEMPTION.with(|flag| flag.set(true));
        let guard = SetidExemptionGuard;
        assert!(crate::os::current_has_setid_exemption());

        let setid_mode = NodePermission::from_bits_truncate(0o6755);
        let cleared_mode = NodePermission::from_bits_truncate(0o0755);
        let domain = axfs_ng_vfs::VfsDomain::new();
        let test_fs = TestFilesystem {
            domain: domain.clone(),
            readonly: false,
        };
        let filesystem = Filesystem::new(&domain, Arc::new(test_fs.clone()));
        let node = Arc::new(PrivClearingTestFile::new(
            test_fs,
            setid_mode,
            b"original",
            WritebackPolicy::SYNCHRONOUS,
        ));
        let location = Location::new(
            Mountpoint::new_root(&filesystem),
            DirEntry::new_file(FileNode::new(node.clone()), Reference::root()),
        );
        let file = File::new(
            FileBackend::new_direct(location.clone()),
            FileFlags::READ | FileFlags::WRITE,
        );

        // Default wrappers consult the thread exemption hook and keep set-id bits.
        assert_eq!(file.write_at(&b"A"[..], 0).unwrap(), 1);
        assert_eq!(node.mode.lock().unwrap().bits(), setid_mode.bits());
        file.set_len(6).unwrap();
        assert_eq!(node.mode.lock().unwrap().bits(), setid_mode.bits());

        // Explicit preserve_privs = false must clear set-id bits regardless of the hook.
        assert_eq!(file.write_at_with_privs(&b"B"[..], 0, false).unwrap(), 1);
        assert_eq!(node.mode.lock().unwrap().bits(), cleared_mode.bits());

        location
            .update_metadata(MetadataUpdate {
                mode: Some(setid_mode),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(node.mode.lock().unwrap().bits(), setid_mode.bits());

        file.set_len_with_privs(4, false).unwrap();
        assert_eq!(node.mode.lock().unwrap().bits(), cleared_mode.bits());

        drop(guard);
        assert!(!crate::os::current_has_setid_exemption());
    }
}
