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
pub use backend::{FileBackend, MAX_PACKET_RECORD, OpenedFileIo};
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
            && self.file.flags().contains(FileFlags::APPEND)
        {
            let (written, new_size) = self.file.append(src).map_err(vfs_error_to_io_error)?;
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
        // `write()` via the `File::append` branch). Setting
        // initial position to EOF would break read() on RDONLY|APPEND
        // (read sees EOF immediately) — see bug-open-rdonly-append-promotes-rw.
        let position = if inner.location().flags().contains(NodeFlags::STREAM) {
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

    /// Returns a reference to the underlying [`Location`].
    pub fn location(&self) -> &Location {
        self.inner.location()
    }

    /// Reads a number of bytes starting from a given offset.
    pub fn read_at(&self, dst: impl Write + IoBufMut, offset: u64) -> VfsResult<usize> {
        self.access(FileFlags::READ)?.read_at(dst, offset)
    }

    fn record_written(&self, backend: &FileBackend, written: usize) {
        if written == 0 {
            return;
        }
        let flags = match backend {
            FileBackend::Cached(file) if file.in_memory() => return,
            FileBackend::Opened { io, .. } => io.flags(),
            _ => backend.location().flags(),
        };
        if !flags.contains(NodeFlags::SYNCHRONOUS_MTIME) {
            self.access_flags.fetch_or(2, Ordering::AcqRel);
        } else if let FileBackend::Cached(file) = backend {
            // Buffered writes bypass the inode's direct write hook. Deferring
            // this stamp to close would overwrite a later explicit utimensat.
            let update = axfs_ng_vfs::MetadataUpdate {
                mtime: Some(crate::os::wall_time()),
                ..Default::default()
            };
            if let Err(err) = file.location().update_metadata(update) {
                // The bytes are already committed to the cache.
                warn!("Failed to update cached file times after write: {err:?}");
            }
        }
    }

    /// Writes a number of bytes starting from a given offset.
    pub fn write_at(&self, src: impl Read + IoBuf, offset: u64) -> VfsResult<usize> {
        let backend = self.access(FileFlags::WRITE)?;
        let written = backend.write_at(src, offset)?;
        self.record_written(backend, written);
        Ok(written)
    }

    /// Appends `src` to the end of the file, returning `(written, new_size)`.
    pub fn append(&self, src: impl Read + IoBuf) -> VfsResult<(usize, u64)> {
        let backend = self.access(FileFlags::WRITE | FileFlags::APPEND)?;
        let (written, new_size) = backend.append(src)?;
        self.record_written(backend, written);
        Ok((written, new_size))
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

fn needs_metadata_update_on_drop(location: &Location, access_flags: u8) -> bool {
    access_flags != 0 && !location.is_readonly()
}

#[cfg(test)]
static DROP_METADATA_UPDATE_ATTEMPTS: AtomicUsize = AtomicUsize::new(0);

impl Drop for File {
    fn drop(&mut self) {
        let flags = self.access_flags.load(Ordering::Acquire);
        let location = self.location();
        if needs_metadata_update_on_drop(location, flags) {
            #[cfg(test)]
            DROP_METADATA_UPDATE_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
            let now = crate::os::wall_time();
            let result = if flags & 2 != 0 {
                location.update_metadata(axfs_ng_vfs::MetadataUpdate {
                    atime: (flags & 1 != 0).then_some(now),
                    mtime: Some(now),
                    ..Default::default()
                })
            } else {
                location.touch_atime(now)
            };
            if let Err(err) = result
                && err != VfsError::OperationNotSupported
            {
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
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    use axfs_ng_vfs::{
        DeviceId, DirEntry, FileNode, Filesystem, FilesystemOps, Metadata, MetadataUpdate,
        Mountpoint, NodeOps, NodePermission, NodeType, Reference, RegularFileOps, StatFs,
        TimestampOps,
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
        metadata_updates: Arc<AtomicUsize>,
        last_metadata_update: Arc<std::sync::Mutex<Option<MetadataUpdate>>>,
        read_record_size: Option<usize>,
        packet_record: Option<Arc<std::sync::Mutex<alloc::vec::Vec<u8>>>>,
        cached_backing: Option<Arc<std::sync::Mutex<alloc::vec::Vec<u8>>>>,
        resident_data: Option<axfs_ng_vfs::RawSpinLock<axfs_ng_vfs::TypeMap>>,
        synchronous_mtime: bool,
        fail_metadata_updates: Option<VfsError>,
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
                metadata_updates: Arc::new(AtomicUsize::new(0)),
                last_metadata_update: Arc::new(std::sync::Mutex::new(None)),
                read_record_size: None,
                packet_record: None,
                cached_backing: None,
                resident_data: None,
                synchronous_mtime: false,
                fail_metadata_updates: None,
            }
        }

        fn with_in_memory_error(mut self, err: VfsError) -> Self {
            let pages = crate::file::ResidentPages::new(|_, _| Ok(()));
            let mut map = axfs_ng_vfs::TypeMap::new();
            map.insert(pages);
            self.resident_data = Some(axfs_ng_vfs::RawSpinLock::new(map));
            self.fail_metadata_updates = Some(err);
            self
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
                size: self
                    .cached_backing
                    .as_ref()
                    .map_or(1, |backing| backing.lock().unwrap().len() as u64),
                block_size: 1,
                blocks: 1,
                rdev: DeviceId::default(),
                atime: Duration::ZERO,
                mtime: Duration::ZERO,
                ctime: Duration::ZERO,
            })
        }

        fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()> {
            if let Some(err) = self.fail_metadata_updates {
                return Err(err);
            }
            self.metadata_updates.fetch_add(1, Ordering::Relaxed);
            *self.last_metadata_update.lock().unwrap() = Some(update);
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
            let mut flags = if self.resident_data.is_some() {
                NodeFlags::ALWAYS_CACHE | NodeFlags::SYNCHRONOUS_MTIME
            } else if self.packet_record.is_some() {
                NodeFlags::NON_CACHEABLE | NodeFlags::PACKET
            } else if self.read_record_size.is_some() {
                NodeFlags::NON_CACHEABLE
            } else {
                NodeFlags::empty()
            };
            if self.synchronous_mtime {
                flags |= NodeFlags::SYNCHRONOUS_MTIME;
            }
            flags
        }

        fn inode_user_data(&self) -> Option<&axfs_ng_vfs::RawSpinLock<axfs_ng_vfs::TypeMap>> {
            self.resident_data.as_ref()
        }

        fn timestamp_ops(&self) -> Option<&dyn TimestampOps> {
            Some(self)
        }
    }

    impl TimestampOps for MetadataTrackingTestFile {
        fn touch_after_mutation(&self) -> VfsResult<()> {
            self.update_metadata(MetadataUpdate {
                mtime: Some(Duration::ZERO),
                ..Default::default()
            })
        }

        fn touch_atime(&self, atime: Duration) -> VfsResult<()> {
            self.metadata_updates.fetch_add(1, Ordering::Relaxed);
            *self.last_metadata_update.lock().unwrap() = Some(MetadataUpdate {
                atime: Some(atime),
                ..Default::default()
            });
            Ok(())
        }
    }

    impl RegularFileOps for MetadataTrackingTestFile {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
            if let Some(store) = self.cached_backing.as_ref().or(self.packet_record.as_ref()) {
                let data = store.lock().unwrap();
                let start = (offset as usize).min(data.len());
                let slice = &data[start..];
                let count = slice.len().min(buf.len());
                buf[..count].copy_from_slice(&slice[..count]);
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
            if let Some(backing) = &self.cached_backing {
                let mut backing = backing.lock().unwrap();
                let start = offset as usize;
                let end = start.saturating_add(buf.len());
                if end > backing.len() {
                    backing.resize(end, 0);
                }
                backing[start..end].copy_from_slice(buf);
                return Ok(buf.len());
            }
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

        fn set_len(&self, len: u64) -> VfsResult<()> {
            if let Some(backing) = &self.cached_backing {
                backing.lock().unwrap().resize(len as usize, 0);
                Ok(())
            } else if self.resident_data.is_some() {
                Ok(())
            } else {
                Err(VfsError::ReadOnlyFilesystem)
            }
        }
    }

    fn test_entry(node: Arc<MetadataTrackingTestFile>) -> DirEntry {
        DirEntry::new_file(FileNode::new(node), Reference::root())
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

    #[test]
    fn write_only_file_drop_omits_atime_update() {
        let _guard = DROP_METADATA_UPDATE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reset_drop_metadata_update_attempts();
        let mut node = MetadataTrackingTestFile::fixture(false);
        node.packet_record = Some(Arc::new(std::sync::Mutex::new(alloc::vec::Vec::new())));
        let metadata_updates = node.metadata_updates.clone();
        let last_update = node.last_metadata_update.clone();
        let location = node.into_location();
        let file = File::new(FileBackend::new_direct(location), FileFlags::WRITE);
        assert_eq!(file.write(b"hello".as_slice()).unwrap(), 5);
        drop(file);

        assert_eq!(metadata_updates.load(Ordering::Relaxed), 1);
        let update = last_update
            .lock()
            .unwrap()
            .take()
            .expect("drop update recorded");
        assert!(update.atime.is_none());
        assert!(update.mtime.is_some());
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
    fn packet_append_requires_write_access_and_commits_only_valid_records() {
        let _guard = DROP_METADATA_UPDATE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut node = MetadataTrackingTestFile::fixture(false);
        node.packet_record = Some(Arc::new(std::sync::Mutex::new(vec![3])));
        let location = node.into_location();
        let readonly = OpenOptions::new()
            .read(true)
            .append(true)
            .open_loc(location.clone())
            .unwrap()
            .into_file()
            .unwrap();
        assert_eq!(
            readonly.append(b"x".as_slice()),
            Err(VfsError::BadFileDescriptor)
        );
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
    fn positioned_write_marks_deferred_mtime_without_atime() {
        let _guard = DROP_METADATA_UPDATE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut node = MetadataTrackingTestFile::fixture(false);
        node.packet_record = Some(Arc::new(std::sync::Mutex::new(alloc::vec::Vec::new())));
        let updates = Arc::clone(&node.metadata_updates);
        let last_update = Arc::clone(&node.last_metadata_update);
        let location = node.into_location();
        let file = File::new(
            FileBackend::Direct(location),
            FileFlags::READ | FileFlags::WRITE,
        );

        assert_eq!(file.write_at(b"hello".as_slice(), 0).unwrap(), 5);
        drop(file);

        assert_eq!(updates.load(Ordering::Relaxed), 1);
        let update = last_update.lock().unwrap().take().unwrap();
        assert_eq!(update.atime, None);
        assert!(update.mtime.is_some());
    }

    #[test]
    fn synchronous_mtime_stamps_cached_writes_before_close_and_skips_direct_drop() {
        let _guard = DROP_METADATA_UPDATE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        crate::os::memory::test_support::with_test_page_provider(true, |_| {
            let mut direct_node = MetadataTrackingTestFile::fixture(false);
            direct_node.packet_record =
                Some(Arc::new(std::sync::Mutex::new(alloc::vec::Vec::new())));
            direct_node.synchronous_mtime = true;
            let direct_updates = Arc::clone(&direct_node.metadata_updates);
            let direct_file = File::new(
                FileBackend::Direct(direct_node.into_location()),
                FileFlags::WRITE,
            );
            assert_eq!(direct_file.write_at(b"hello".as_slice(), 0).unwrap(), 5);
            drop(direct_file);
            assert_eq!(direct_updates.load(Ordering::Relaxed), 0);

            let mut cached_node = MetadataTrackingTestFile::fixture(false);
            cached_node.cached_backing =
                Some(Arc::new(std::sync::Mutex::new(alloc::vec::Vec::new())));
            cached_node.synchronous_mtime = true;
            let cached_updates = Arc::clone(&cached_node.metadata_updates);
            let cached_last_update = Arc::clone(&cached_node.last_metadata_update);
            let cached_backend = FileBackend::Cached(
                crate::file::CachedFile::get_or_create(cached_node.into_location()).unwrap(),
            );
            let cached_file = File::new(cached_backend, FileFlags::WRITE);
            assert_eq!(cached_file.write_at(b"hello".as_slice(), 0).unwrap(), 5);
            assert_eq!(cached_updates.load(Ordering::Relaxed), 1);
            drop(cached_file);
            assert_eq!(cached_updates.load(Ordering::Relaxed), 1);
            let update = cached_last_update.lock().unwrap().take().unwrap();
            assert_eq!(update.atime, None);
            assert!(update.mtime.is_some());
        });
    }

    #[test]
    fn in_memory_write_propagates_metadata_update_error() {
        crate::os::memory::test_support::with_test_page_provider(true, |_| {
            let node = MetadataTrackingTestFile::fixture(false).with_in_memory_error(VfsError::Io);
            let location = node.into_location();
            let backend =
                FileBackend::Cached(crate::file::CachedFile::get_or_create(location).unwrap());
            let file = File::new(backend, FileFlags::WRITE);

            assert_eq!(file.write_at(b"x".as_slice(), 0), Err(VfsError::Io));
        });
    }

    #[cfg(feature = "native-resident")]
    #[test]
    fn in_memory_operate_range_updates_timestamps_and_respects_readonly() {
        use core::sync::atomic::AtomicU64;

        use axfs_ng_vfs::{CreateAttr, CreateSpec};
        use axfs_ramfs::{MemoryFs, MemoryKind};

        static RANGE_CLOCK_SECS: AtomicU64 = AtomicU64::new(0);
        fn step_clock() -> Duration {
            Duration::from_secs(RANGE_CLOCK_SECS.load(Ordering::Acquire))
        }

        let _guard = DROP_METADATA_UPDATE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        crate::os::memory::test_support::with_test_page_provider(true, |_| {
            RANGE_CLOCK_SECS.store(100, Ordering::Release);
            let domain = axfs_ng_vfs::VfsDomain::new();
            let (fs, _) = MemoryFs::create_with_clock(
                &domain,
                MemoryKind::Tmpfs {
                    bytes: None,
                    inodes: None,
                },
                crate::file::resident_file,
                step_clock,
            );
            let root = Mountpoint::new_root(&fs).root_location();
            let loc = root
                .create(
                    "range",
                    CreateSpec::Regular,
                    CreateAttr::new(NodePermission::from_bits_truncate(0o644), 0, 0),
                )
                .unwrap();

            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open_loc(loc.clone())
                .unwrap()
                .into_file()
                .unwrap();

            RANGE_CLOCK_SECS.store(200, Ordering::Release);
            file.preallocate(0, 64, PreallocationMode::ExtendSize)
                .unwrap();
            let allocated = loc.metadata().unwrap();
            assert_eq!(allocated.ctime, Duration::from_secs(200));
            assert_eq!(allocated.mtime, allocated.ctime);

            RANGE_CLOCK_SECS.store(250, Ordering::Release);
            file.preallocate(0, 16, PreallocationMode::ExtendSize)
                .unwrap();
            let non_extending = loc.metadata().unwrap();
            assert_eq!(non_extending.size, 64);
            assert_eq!(non_extending.ctime, Duration::from_secs(250));
            assert_eq!(non_extending.mtime, non_extending.ctime);

            RANGE_CLOCK_SECS.store(260, Ordering::Release);
            assert_eq!(
                file.preallocate(0, 16, PreallocationMode::KeepSize),
                Err(VfsError::OperationNotSupported)
            );
            let unsupported = loc.metadata().unwrap();
            assert_eq!(unsupported.size, 64);
            assert_eq!(unsupported.ctime, Duration::from_secs(250));
            assert_eq!(unsupported.mtime, unsupported.ctime);

            RANGE_CLOCK_SECS.store(300, Ordering::Release);
            file.operate_range(
                0,
                32,
                FileRangeOperation::ZeroRange(PreallocationMode::KeepSize),
            )
            .unwrap();
            assert_eq!(loc.metadata().unwrap().ctime, Duration::from_secs(300));

            RANGE_CLOCK_SECS.store(400, Ordering::Release);
            file.operate_range(0, 32, FileRangeOperation::PunchHole)
                .unwrap();
            assert_eq!(loc.metadata().unwrap().ctime, Duration::from_secs(400));

            RANGE_CLOCK_SECS.store(500, Ordering::Release);
            let cached = match file.backend().unwrap() {
                FileBackend::Cached(cached) => cached.clone(),
                _ => panic!("expected cached tmpfs backend"),
            };
            let io: &crate::file::CacheIo = &cached;
            io.set_len(96).unwrap();
            let resized = loc.metadata().unwrap();
            assert_eq!(resized.ctime, Duration::from_secs(500));
            assert_eq!(resized.mtime, resized.ctime);

            RANGE_CLOCK_SECS.store(550, Ordering::Release);
            io.set_len(96).unwrap();
            let same_len = loc.metadata().unwrap();
            assert_eq!(same_len.size, 96);
            assert_eq!(same_len.ctime, Duration::from_secs(550));
            assert_eq!(same_len.mtime, same_len.ctime);
            RANGE_CLOCK_SECS.store(600, Ordering::Release);
            io.write_at(b"x".as_slice(), 0).unwrap();
            let written = loc.metadata().unwrap();
            assert_eq!(written.ctime, Duration::from_secs(600));
            assert_eq!(written.mtime, written.ctime);
            RANGE_CLOCK_SECS.store(700, Ordering::Release);
            loc.mountpoint().set_filesystem_readonly(true).unwrap();
            cached.set_len(128).unwrap();
            assert_eq!(loc.metadata().unwrap().ctime, written.ctime);
        });
    }
}
