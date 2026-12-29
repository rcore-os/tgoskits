use alloc::sync::Arc;
#[cfg(test)]
use core::sync::atomic::AtomicUsize;
use core::sync::atomic::{AtomicU8, Ordering};

use ax_io::{SeekFrom, prelude::*};
use axfs_ng_vfs::{
    FileExtentMap, FileExtentTarget, FileRangeOperation, Location, NodeFlags, PinnedLocation,
    PreallocationMode, VfsError, VfsResult, path::Path,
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
pub use backend::{
    FileBackend, MAX_PACKET_RECORD, OpenedFileIo, StagedWriteError, StagedWritePolicy,
    is_staged_stream_flags, write_staged,
};
pub use data::{FileDataBinding, FileDataHandle};

/// Provides `std::fs::File`-like interface.
pub struct File {
    pub(super) write_access: Option<Arc<WriteAccess>>,
    inner: FileBackend,
    flags: AtomicU8,
    position: Option<Mutex<u64>>,
    access_flags: AtomicU8,
    // Field drop order keeps the lease through backend/owner destruction.
    mount_lease: Option<PinnedLocation>,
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
        self.file.check_write()?;
        if !self.file.location().node_type().is_device()
            && let Ok(f) = self.file.access(FileFlags::APPEND)
        {
            let (written, new_size) = f.append(src).map_err(vfs_error_to_io_error)?;
            if written != 0 {
                *self.position = new_size;
            }
            Ok(written)
        } else {
            self.write_at_current(src).map_err(vfs_error_to_io_error)
        }
    }

    /// Writes at the locked offset, ignoring append like [File::write_at].
    /// Used when the caller has already bounded the write at this position.
    pub fn write_at_current(&mut self, src: impl Read + IoBuf) -> VfsResult<usize> {
        let written = self.file.write_at(src, *self.position)?;
        *self.position += written as u64;
        Ok(written)
    }
}

impl File {
    /// Binds an opened driver's I/O while retaining the inode used for lookup,
    /// permission checks and file metadata.
    pub fn bind_opened_io(mut self, io: Arc<dyn OpenedFileIo>) -> Self {
        self.position =
            (!io.flags().contains(NodeFlags::STREAM)).then(|| Mutex::new_initialized(0));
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
            Some(Mutex::new_initialized(0))
        };
        Self {
            write_access: None,
            mount_lease: None,
            inner,
            flags: AtomicU8::new(flags.bits()),
            position,
            access_flags: AtomicU8::new(0),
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

    /// Reads a number of bytes starting from a given offset.
    pub fn read_at(&self, dst: impl Write + IoBufMut, offset: u64) -> VfsResult<usize> {
        self.access(FileFlags::READ)?.read_at(dst, offset)
    }

    /// Writes a number of bytes starting from a given offset.
    pub fn write_at(&self, src: impl Read + IoBuf, offset: u64) -> VfsResult<usize> {
        self.access(FileFlags::WRITE)?.write_at(src, offset)
    }

    /// Truncates or extends the file to `len` bytes.
    pub fn set_len(&self, len: u64) -> VfsResult<()> {
        self.access(FileFlags::WRITE)?.set_len(len)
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
        self.access(FileFlags::WRITE)?
            .operate_range(offset, len, operation)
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
        self.access_flags.fetch_or(1, Ordering::AcqRel);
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

    fn record_write_access(&self) {
        self.access_flags.fetch_or(3, Ordering::AcqRel);
    }

    fn check_write(&self) -> ax_io::Result<()> {
        // O_RDONLY|O_APPEND must not grant write access.
        self.access(FileFlags::WRITE)
            .map_err(vfs_error_to_io_error)?;
        self.record_write_access();
        Ok(())
    }

    /// Performs a single non-looping write of caller-staged byte-stream data
    /// through a bound [`OpenedFileIo`] stream handle.
    ///
    /// Only positionless `STREAM`, non-`PACKET`, non-`BLOCKING` opened
    /// backends are accepted; other files fail with [`VfsError::InvalidInput`]
    /// without falling back to regular or record-oriented writes.
    pub fn write_stream_once(&self, bytes: &[u8]) -> VfsResult<usize> {
        let backend = self.access(FileFlags::WRITE)?;
        if self.position.is_some() {
            return Err(VfsError::InvalidInput);
        }
        let written = backend.write_stream_once(bytes)?;
        if written > 0 {
            self.record_write_access();
        }
        Ok(written)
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

fn needs_metadata_update_on_drop(location: &Location, access_flags: u8) -> bool {
    access_flags != 0 && !location.is_readonly()
}

#[cfg(test)]
static DROP_METADATA_UPDATE_ATTEMPTS: AtomicUsize = AtomicUsize::new(0);

#[cfg(test)]
std::thread_local! {
    static TEST_DROP_WALL_TIME: core::cell::Cell<Option<axfs_ng_vfs::FileTime>> =
        const { core::cell::Cell::new(None) };
}

fn drop_wall_time() -> axfs_ng_vfs::FileTime {
    #[cfg(test)]
    if let Some(time) = TEST_DROP_WALL_TIME.with(core::cell::Cell::get) {
        return time;
    }
    axfs_ng_vfs::FileTime::from_duration_saturating(crate::os::wall_time())
}

impl Drop for File {
    fn drop(&mut self) {
        let flags = self.access_flags.load(Ordering::Acquire);
        if needs_metadata_update_on_drop(self.inner.location(), flags) {
            #[cfg(test)]
            DROP_METADATA_UPDATE_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
            let read = flags & 1 != 0;
            let written = flags & 2 != 0;
            let result = self.inner.location().with_metadata_transaction(|tx| {
                // Sample once inside the inode transaction so commit order matches
                // timestamp order. Pure reads update only `atime`; writes update
                // both `mtime` and `ctime` with the same sample.
                let now = drop_wall_time();
                let update = axfs_ng_vfs::MetadataUpdate {
                    atime: read.then_some(now),
                    mtime: written.then_some(now),
                    ctime: written.then_some(now),
                    ..Default::default()
                };
                tx.update(update)
            });
            if let Err(err) = result {
                warn!("Failed to update file times on drop: {err:?}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;
    use core::{
        any::Any,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use axfs_ng_vfs::{
        DeviceId, DirEntry, FileNode, FileTime, Filesystem, FilesystemOps, Metadata,
        MetadataUpdate, Mountpoint, NodeOps, NodePermission, NodeType, Reference, RegularFileOps,
        StatFs,
    };

    use super::*;

    #[derive(Clone)]
    struct TestFilesystem {
        domain: Arc<axfs_ng_vfs::VfsDomain>,
        readonly: bool,
    }

    static DROP_METADATA_UPDATE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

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
            test_entry(Arc::new(MetadataTrackingTestFile::new(self.clone())))
        }

        fn stat(&self) -> VfsResult<StatFs> {
            Err(VfsError::InvalidInput)
        }
    }

    struct MetadataTrackingTestFile {
        filesystem: TestFilesystem,
        metadata_lock: axfs_ng_vfs::InodeLock,
        metadata_updates: Arc<AtomicUsize>,
        recorded_updates: Arc<std::sync::Mutex<alloc::vec::Vec<MetadataUpdate>>>,
        read_record_size: Option<usize>,
        packet_record: Option<Arc<std::sync::Mutex<alloc::vec::Vec<u8>>>>,
    }

    impl MetadataTrackingTestFile {
        fn fixture(readonly: bool) -> Self {
            Self::new(TestFilesystem {
                domain: axfs_ng_vfs::VfsDomain::new(),
                readonly,
            })
        }

        fn into_location(self) -> Location {
            let fs = Filesystem::new(&self.filesystem.domain, Arc::new(self.filesystem.clone()));
            Location::new(Mountpoint::new_root(&fs), test_entry(Arc::new(self)))
        }

        fn new(filesystem: TestFilesystem) -> Self {
            Self {
                filesystem,
                metadata_lock: axfs_ng_vfs::InodeLock::new(),
                metadata_updates: Arc::new(AtomicUsize::new(0)),
                recorded_updates: Arc::new(std::sync::Mutex::new(alloc::vec::Vec::new())),
                read_record_size: None,
                packet_record: None,
            }
        }
    }

    impl NodeOps for MetadataTrackingTestFile {
        fn inode(&self) -> u64 {
            1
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
                size: 1,
                block_size: 1,
                blocks: 1,
                rdev: DeviceId::default(),
                atime: FileTime::ZERO,
                mtime: FileTime::ZERO,
                ctime: FileTime::ZERO,
            })
        }

        fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()> {
            self.metadata_updates.fetch_add(1, Ordering::Relaxed);
            self.recorded_updates.lock().unwrap().push(update);
            Ok(())
        }

        fn metadata_lock(&self) -> Option<&axfs_ng_vfs::InodeLock> {
            Some(&self.metadata_lock)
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
            let Some(record) = &self.packet_record else {
                return Err(VfsError::ReadOnlyFilesystem);
            };
            if offset != 0 || buf.last() == Some(&0xff) {
                return Err(VfsError::InvalidInput);
            }
            *record.lock().unwrap() = buf.to_vec();
            Ok(buf.len())
        }

        fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
            self.write_at(buf, 0).map(|count| (count, count as u64))
        }

        fn set_len(&self, _len: u64) -> VfsResult<()> {
            Err(VfsError::ReadOnlyFilesystem)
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
        let _guard = DROP_METADATA_UPDATE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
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
        let _guard = DROP_METADATA_UPDATE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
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

    #[cfg(feature = "vfs")]
    mod opened_operations {
        use alloc::vec::Vec;
        use core::sync::atomic::AtomicBool;

        use axfs_ng_vfs::{
            AccessPolicy, AllowAllPolicy, OpenAccess,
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
            let _guard = DROP_METADATA_UPDATE_TEST_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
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
            metadata_lock: axfs_ng_vfs::InodeLock,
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
                    metadata_lock: axfs_ng_vfs::InodeLock::new(),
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
                    atime: FileTime::ZERO,
                    mtime: FileTime::ZERO,
                    ctime: FileTime::ZERO,
                })
            }

            fn update_metadata(&self, _update: MetadataUpdate) -> VfsResult<()> {
                Ok(())
            }

            fn metadata_lock(&self) -> Option<&axfs_ng_vfs::InodeLock> {
                Some(&self.metadata_lock)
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
                    metadata_lock: axfs_ng_vfs::InodeLock::new(),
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
            let _guard = DROP_METADATA_UPDATE_TEST_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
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
    }

    fn reset_drop_metadata_update_attempts() {
        DROP_METADATA_UPDATE_ATTEMPTS.store(0, Ordering::Relaxed);
    }

    #[test]
    fn readonly_file_drop_skips_metadata_update_after_read() {
        let _guard = DROP_METADATA_UPDATE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reset_drop_metadata_update_attempts();
        let node = MetadataTrackingTestFile::fixture(true);
        let metadata_updates = node.metadata_updates.clone();
        let location = node.into_location();
        let file = File::new(FileBackend::new_direct(location), FileFlags::READ);
        let mut byte = [0];
        assert_eq!(file.read(&mut byte[..]).unwrap(), 1);
        drop(file);

        assert_eq!(metadata_updates.load(Ordering::Relaxed), 0);
        assert_eq!(DROP_METADATA_UPDATE_ATTEMPTS.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn writable_file_drop_updates_metadata_after_read() {
        let _guard = DROP_METADATA_UPDATE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reset_drop_metadata_update_attempts();
        let node = MetadataTrackingTestFile::fixture(false);
        let metadata_updates = node.metadata_updates.clone();
        let location = node.into_location();
        let file = File::new(FileBackend::new_direct(location), FileFlags::READ);
        let mut byte = [0];
        assert_eq!(file.read(&mut byte[..]).unwrap(), 1);
        drop(file);

        assert_eq!(metadata_updates.load(Ordering::Relaxed), 1);
        assert_eq!(DROP_METADATA_UPDATE_ATTEMPTS.load(Ordering::Relaxed), 1);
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
        let _guard = DROP_METADATA_UPDATE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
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
        let _guard = DROP_METADATA_UPDATE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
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

    #[test]
    fn drop_separates_read_atime_from_write_mtime_and_ctime() {
        let _guard = DROP_METADATA_UPDATE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut node = MetadataTrackingTestFile::fixture(false);
        node.packet_record = Some(Arc::new(std::sync::Mutex::new(b"hi".to_vec())));
        let updates = node.recorded_updates.clone();
        let location = node.into_location();

        let t1 = FileTime::new(1_700_000_100, 123_000_000).unwrap();
        let t2 = FileTime::new(1_700_000_200, 456_000_000).unwrap();

        struct ResetWallTime;
        impl Drop for ResetWallTime {
            fn drop(&mut self) {
                TEST_DROP_WALL_TIME.with(|cell| cell.set(None));
            }
        }
        let _reset = ResetWallTime;

        // Pure read at t1 -> drop at t2: only atime is updated; ctime is omitted.
        TEST_DROP_WALL_TIME.with(|cell| cell.set(Some(t1)));
        let reader = File::new(FileBackend::new_direct(location.clone()), FileFlags::READ);
        let mut buf = [0u8; 2];
        assert_eq!(reader.read(&mut buf[..]).unwrap(), 2);
        TEST_DROP_WALL_TIME.with(|cell| cell.set(Some(t2)));
        drop(reader);

        {
            let recorded = updates.lock().unwrap();
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0].atime, Some(t2));
            assert_eq!(recorded[0].mtime, None);
            assert_eq!(recorded[0].ctime, None);
        }

        // Write at t1 -> delayed drop at t2: mtime and ctime share the single t2 sample.
        TEST_DROP_WALL_TIME.with(|cell| cell.set(Some(t1)));
        let writer = File::new(FileBackend::new_direct(location), FileFlags::WRITE);
        assert_eq!(writer.write(&b"ok"[..]).unwrap(), 2);
        TEST_DROP_WALL_TIME.with(|cell| cell.set(Some(t2)));
        drop(writer);

        let recorded = updates.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[1].mtime, Some(t2));
        assert_eq!(recorded[1].ctime, Some(t2));
        assert_eq!(recorded[1].atime, Some(t2));
    }

    struct SpyOpenedIo {
        flags: NodeFlags,
        calls: Arc<AtomicUsize>,
        responses: std::sync::Mutex<alloc::collections::VecDeque<VfsResult<usize>>>,
        written: std::sync::Mutex<alloc::vec::Vec<(u64, alloc::vec::Vec<u8>)>>,
    }

    impl SpyOpenedIo {
        fn new(
            flags: NodeFlags,
            responses: impl IntoIterator<Item = VfsResult<usize>>,
        ) -> Arc<Self> {
            Arc::new(Self {
                flags,
                calls: Arc::new(AtomicUsize::new(0)),
                responses: std::sync::Mutex::new(responses.into_iter().collect()),
                written: std::sync::Mutex::new(alloc::vec::Vec::new()),
            })
        }
    }

    impl OpenedFileIo for SpyOpenedIo {
        fn len(&self) -> VfsResult<u64> {
            Ok(0)
        }

        fn flags(&self) -> NodeFlags {
            self.flags
        }

        fn read_at(&self, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
            Ok(0)
        }

        fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.written.lock().unwrap().push((offset, buf.to_vec()));
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(buf.len()))
        }

        fn sync(&self, _data_only: bool) -> VfsResult<()> {
            Ok(())
        }
    }

    #[test]
    fn write_stream_once_enforces_access_accounting_empty_retry_and_flags() {
        let _guard = DROP_METADATA_UPDATE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reset_drop_metadata_update_attempts();

        let make_location = || {
            let file = MetadataTrackingTestFile::fixture(false);
            let updates = file.metadata_updates.clone();
            (file.into_location(), updates)
        };

        // 1. Read-only handle must fail permission check without invoking backend or updating metadata.
        let (ro_loc, ro_updates) = make_location();
        let ro_io = SpyOpenedIo::new(NodeFlags::NON_CACHEABLE | NodeFlags::STREAM, []);
        let ro_file = File::new(FileBackend::new_direct(ro_loc), FileFlags::READ)
            .bind_opened_io(ro_io.clone());
        assert_eq!(
            ro_file.write_stream_once(b"abc"),
            Err(VfsError::BadFileDescriptor)
        );
        assert_eq!(ro_io.calls.load(Ordering::Relaxed), 0);
        drop(ro_file);
        assert_eq!(ro_updates.load(Ordering::Relaxed), 0);

        // 2. Empty slice still reaches bound IO (e.g. peer EIO check) without false metadata updates.
        let (empty_loc, empty_updates) = make_location();
        let empty_io = SpyOpenedIo::new(
            NodeFlags::NON_CACHEABLE | NodeFlags::STREAM,
            [Err(VfsError::Io), Ok(0)],
        );
        let empty_file = File::new(FileBackend::new_direct(empty_loc), FileFlags::WRITE)
            .bind_opened_io(empty_io.clone());
        assert_eq!(empty_file.write_stream_once(&[]), Err(VfsError::Io));
        assert_eq!(empty_file.write_stream_once(&[]), Ok(0));
        assert_eq!(empty_io.calls.load(Ordering::Relaxed), 2);
        assert_eq!(
            *empty_io.written.lock().unwrap(),
            alloc::vec![(0, alloc::vec![]), (0, alloc::vec![])]
        );
        drop(empty_file);
        assert_eq!(empty_updates.load(Ordering::Relaxed), 0);

        // 3. WouldBlock preserves slice for retry; positive progress triggers single backend call
        // and updates metadata on Drop.
        let (rw_loc, rw_updates) = make_location();
        let rw_io = SpyOpenedIo::new(
            NodeFlags::NON_CACHEABLE | NodeFlags::STREAM,
            [Err(VfsError::WouldBlock), Ok(2)],
        );
        let rw_file = File::new(
            FileBackend::new_direct(rw_loc),
            FileFlags::READ | FileFlags::WRITE,
        )
        .bind_opened_io(rw_io.clone());
        let staged = b"hello";
        assert_eq!(rw_file.write_stream_once(staged), Err(VfsError::WouldBlock));
        assert_eq!(rw_file.write_stream_once(staged), Ok(2));
        assert_eq!(rw_io.calls.load(Ordering::Relaxed), 2);
        assert_eq!(
            *rw_io.written.lock().unwrap(),
            alloc::vec![(0, b"hello".to_vec()), (0, b"hello".to_vec())]
        );
        drop(rw_file);
        assert_eq!(rw_updates.load(Ordering::Relaxed), 1);

        // 4. Non-STREAM, PACKET, BLOCKING, and unbound Direct files must all be rejected.
        for bad_flags in [
            NodeFlags::NON_CACHEABLE,
            NodeFlags::STREAM | NodeFlags::PACKET,
            NodeFlags::STREAM | NodeFlags::BLOCKING,
        ] {
            let (loc, updates) = make_location();
            let io = SpyOpenedIo::new(bad_flags, []);
            let file = File::new(FileBackend::new_direct(loc), FileFlags::WRITE)
                .bind_opened_io(io.clone());
            assert_eq!(file.write_stream_once(b"x"), Err(VfsError::InvalidInput));
            assert_eq!(io.calls.load(Ordering::Relaxed), 0);
            drop(file);
            assert_eq!(updates.load(Ordering::Relaxed), 0);
        }

        let (direct_loc, direct_updates) = make_location();
        let direct_file = File::new(FileBackend::new_direct(direct_loc), FileFlags::WRITE);
        assert_eq!(
            direct_file.write_stream_once(b"x"),
            Err(VfsError::InvalidInput)
        );
        drop(direct_file);
        assert_eq!(direct_updates.load(Ordering::Relaxed), 0);

        // 5. Out-of-bounds return from a stream backend is rejected as a contract error.
        let (oob_loc, oob_updates) = make_location();
        let oob_io = SpyOpenedIo::new(NodeFlags::NON_CACHEABLE | NodeFlags::STREAM, [Ok(99)]);
        let oob_file =
            File::new(FileBackend::new_direct(oob_loc), FileFlags::WRITE).bind_opened_io(oob_io);
        assert_eq!(
            oob_file.write_stream_once(b"ab"),
            Err(VfsError::InvalidInput)
        );
        drop(oob_file);
        assert_eq!(oob_updates.load(Ordering::Relaxed), 0);

        // 6. Through `write_staged(StreamProgressFirst)`, a contract violation
        //    from `write_stream_once` after earlier committed progress still
        //    propagates `InvalidInput`, whereas a recoverable `WouldBlock` / `Io`
        //    returns the committed byte count.
        let (staged_oob_loc, _) = make_location();
        let staged_oob_io = SpyOpenedIo::new(
            NodeFlags::NON_CACHEABLE | NodeFlags::STREAM,
            [Ok(2), Ok(99)],
        );
        let staged_oob_file = File::new(FileBackend::new_direct(staged_oob_loc), FileFlags::WRITE)
            .bind_opened_io(staged_oob_io);
        let mut src = &b"abcdef"[..];
        let mut scratch = [0u8; 4];
        assert_eq!(
            write_staged(
                &mut src,
                &mut scratch,
                StagedWritePolicy::StreamProgressFirst { nonblocking: false },
                |slice| staged_oob_file.write_stream_once(slice),
            ),
            Err(VfsError::InvalidInput)
        );

        let (staged_io_loc, _) = make_location();
        let staged_io = SpyOpenedIo::new(
            NodeFlags::NON_CACHEABLE | NodeFlags::STREAM,
            [Ok(2), Err(VfsError::Io)],
        );
        let staged_io_file = File::new(FileBackend::new_direct(staged_io_loc), FileFlags::WRITE)
            .bind_opened_io(staged_io);
        let mut src_io = &b"abcdef"[..];
        assert_eq!(
            write_staged(
                &mut src_io,
                &mut scratch,
                StagedWritePolicy::StreamProgressFirst { nonblocking: false },
                |slice| staged_io_file.write_stream_once(slice),
            ),
            Ok(2)
        );
    }

    #[test]
    fn direct_file_write_preserves_offset_packet_single_shot_and_contract_errors() {
        let _guard = DROP_METADATA_UPDATE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // 1. Positioned direct file advances offset across multi-chunk and partial writes,
        //    preserves partial progress on WouldBlock, and propagates non-WouldBlock errors.
        let loc = MetadataTrackingTestFile::fixture(false).into_location();
        let io = SpyOpenedIo::new(
            NodeFlags::NON_CACHEABLE,
            [Ok(4), Ok(3), Err(VfsError::WouldBlock)],
        );
        let file =
            File::new(FileBackend::new_direct(loc), FileFlags::WRITE).bind_opened_io(io.clone());
        assert_eq!(file.write(&b"0123456789"[..]).unwrap(), 7);
        assert_eq!(file.position(), Some(7));
        assert_eq!(
            *io.written.lock().unwrap(),
            alloc::vec![
                (0, b"0123456789".to_vec()),
                (4, b"456789".to_vec()),
                (7, b"789".to_vec()),
            ]
        );

        let loc_err = MetadataTrackingTestFile::fixture(false).into_location();
        let io_err = SpyOpenedIo::new(NodeFlags::NON_CACHEABLE, [Ok(3), Err(VfsError::Io)]);
        let file_err =
            File::new(FileBackend::new_direct(loc_err), FileFlags::WRITE).bind_opened_io(io_err);
        assert!(file_err.write(&b"abcdef"[..]).is_err());

        // Out-of-bounds return on direct write fails with InvalidInput without clamping.
        let loc_oob = MetadataTrackingTestFile::fixture(false).into_location();
        let io_oob = SpyOpenedIo::new(NodeFlags::NON_CACHEABLE, [Ok(10)]);
        let file_oob =
            File::new(FileBackend::new_direct(loc_oob), FileFlags::WRITE).bind_opened_io(io_oob);
        assert_eq!(
            file_oob.write_at(&b"abc"[..], 0),
            Err(VfsError::InvalidInput)
        );

        // 2. PACKET file stages the entire record > DEFAULT_BUF_SIZE in a single write_at call.
        let loc_pkt = MetadataTrackingTestFile::fixture(false).into_location();
        let payload = alloc::vec![0x5a; ax_io::DEFAULT_BUF_SIZE + 128];
        let io_pkt = SpyOpenedIo::new(NodeFlags::NON_CACHEABLE | NodeFlags::PACKET, []);
        let file_pkt = File::new(FileBackend::new_direct(loc_pkt), FileFlags::WRITE)
            .bind_opened_io(io_pkt.clone());
        let slice: &[u8] = payload.as_slice();
        assert_eq!(file_pkt.write(slice).unwrap(), payload.len());
        assert_eq!(file_pkt.position(), Some(payload.len() as u64));
        let recorded = io_pkt.written.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].0, 0);
        assert_eq!(recorded[0].1.len(), payload.len());
    }
}
