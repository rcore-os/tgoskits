use alloc::sync::Arc;
use core::sync::atomic::{AtomicU8, Ordering};

use ax_io::{SeekFrom, prelude::*};
use axfs_ng_vfs::{
    AtimePolicy, FileExtentMap, FileExtentTarget, FileRangeOperation, InodeMetadataGuard, Location,
    MetadataUpdate, NodeFlags, NodePermission, NodeType, PreallocationMode, VfsError, VfsResult,
    path::Path,
};
use axpoll::{IoEvents, Pollable};

use super::{
    access::WriteAccess,
    open::{FileFlags, OpenOptions, OpenResult},
};
use crate::{fs_core::FsContext, os::sync::Mutex, vfs_error_to_io_error};

mod backend;
pub use backend::{FileBackend, MAX_PACKET_RECORD, OpenedFileIo};

/// Provides `std::fs::File`-like interface.
pub struct File {
    pub(super) write_access: Option<Arc<WriteAccess>>,
    inner: FileBackend,
    flags: AtomicU8,
    position: Option<Mutex<u64>>,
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

/// Clears `S_ISUID` and executable `S_ISGID` before content modification on regular files
/// while holding the inode lock.
pub(crate) fn clear_file_privs_locked(
    location: &Location,
    guard: &InodeMetadataGuard<'_>,
) -> VfsResult<()> {
    if crate::os::current_has_setid_exemption() {
        return Ok(());
    }
    if location.entry().clear_privs_override()? {
        return Ok(());
    }
    if location.node_type() != NodeType::RegularFile {
        return Ok(());
    }
    let meta = location.metadata()?;
    let mut updated = meta.mode;
    updated.remove(NodePermission::SET_UID);
    if updated.contains(NodePermission::GROUP_EXEC) {
        updated.remove(NodePermission::SET_GID);
    }
    if updated.bits() != meta.mode.bits() {
        location.update_metadata_locked(
            guard,
            MetadataUpdate {
                mode: Some(updated),
                ..Default::default()
            },
        )?;
    }
    Ok(())
}

/// Updates `mtime` after a logical content modification while holding the inode lock.
pub(crate) fn touch_file_modified_time_locked(location: &Location, guard: &InodeMetadataGuard<'_>) {
    if location.is_readonly() {
        return;
    }
    if let Err(err) = location.update_metadata_locked(
        guard,
        MetadataUpdate {
            mtime: Some(crate::os::wall_time()),
            ..Default::default()
        },
    ) {
        warn!("Failed to update file modification metadata: {err:?}");
    }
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
        let position = if inner.location().flags().contains(NodeFlags::STREAM) {
            None
        } else {
            Some(Mutex::new(0))
        };
        Self {
            write_access: None,
            inner,
            flags: AtomicU8::new(flags.bits()),
            position,
        }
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

    /// Returns a reference to the underlying [`FileBackend`].
    pub fn backend(&self) -> VfsResult<&FileBackend> {
        self.access(FileFlags::empty())?;
        Ok(&self.inner)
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
                if !preserve_privs {
                    clear_file_privs_locked(file.location(), guard)?;
                }
                let written = if preserve_privs {
                    file.write_at_preserving_privs(src, offset)?
                } else {
                    file.write_at(src, offset)?
                };
                if written > 0 {
                    touch_file_modified_time_locked(file.location(), guard);
                }
                Ok(written)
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
                if !preserve_privs {
                    clear_file_privs_locked(file.location(), guard)?;
                }
                if preserve_privs {
                    file.set_len_preserving_privs(len)?;
                } else {
                    file.set_len(len)?;
                }
                touch_file_modified_time_locked(file.location(), guard);
                Ok(())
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
        let is_allocate = matches!(operation, FileRangeOperation::Allocate(_));
        // Aligned with Linux 7.2.10 `ext4_fallocate`: pure preallocation never
        // clears set-id bits and only advances `mtime` when extending `i_size`.
        let preserve_privs = preserve_privs || is_allocate;
        if file.location().node_type() == NodeType::RegularFile {
            file.location().with_inode_lock(|guard| {
                let old_len = if is_allocate {
                    Some(file.location().len()?)
                } else {
                    None
                };
                if !preserve_privs {
                    clear_file_privs_locked(file.location(), guard)?;
                }
                if preserve_privs {
                    file.operate_range_preserving_privs(offset, len, operation)?;
                } else {
                    file.operate_range(offset, len, operation)?;
                }
                let should_touch_mtime = match operation {
                    FileRangeOperation::Allocate(PreallocationMode::ExtendSize) => {
                        offset.saturating_add(len) > old_len.unwrap_or(0)
                    }
                    FileRangeOperation::Allocate(PreallocationMode::KeepSize) => false,
                    _ => true,
                };
                if should_touch_mtime {
                    touch_file_modified_time_locked(file.location(), guard);
                }
                Ok(())
            })
        } else {
            let old_len = if is_allocate {
                Some(file.location().len()?)
            } else {
                None
            };
            if preserve_privs {
                file.operate_range_preserving_privs(offset, len, operation)?;
            } else {
                file.operate_range(offset, len, operation)?;
            }
            let should_touch_mtime = match operation {
                FileRangeOperation::Allocate(PreallocationMode::ExtendSize) => {
                    offset.saturating_add(len) > old_len.unwrap_or(0)
                }
                FileRangeOperation::Allocate(PreallocationMode::KeepSize) => false,
                _ => true,
            };
            if should_touch_mtime {
                touch_file_modified_time_unlocked(file.location());
            }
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

    /// Reads data from the current position, advancing the cursor.
    pub fn read(&self, dst: impl Write + IoBufMut) -> ax_io::Result<usize> {
        if let Some(pos) = self.position.as_ref() {
            let mut pos = pos.lock();
            self.read_at(dst, *pos)
                .map_err(vfs_error_to_io_error)
                .inspect(|n| {
                    *pos += *n as u64;
                })
        } else {
            self.read_at(dst, 0).map_err(vfs_error_to_io_error)
        }
    }

    /// Writes data at the current position (or appends), advancing the cursor.
    pub fn write(&self, src: impl Read + IoBuf) -> ax_io::Result<usize> {
        // WRITE bit is mandatory for any write path, regardless of whether
        // APPEND is set. Otherwise O_RDONLY|O_APPEND fd would silently
        // succeed writes (since access(APPEND) only checks the APPEND bit).
        // Fixes bug-open-rdonly-append-promotes-rw (the part inside axfs).
        self.access(FileFlags::WRITE)
            .map_err(vfs_error_to_io_error)?;
        if let Some(pos) = self.position.as_ref() {
            let mut pos = pos.lock();
            if !self.location().node_type().is_device()
                && let Ok(f) = self.access(FileFlags::APPEND)
            {
                let preserve_privs = crate::os::current_has_setid_exemption();
                if f.location().node_type() == NodeType::RegularFile && !src.is_empty() {
                    f.location().with_inode_lock(|guard| {
                        if !preserve_privs {
                            clear_file_privs_locked(f.location(), guard)
                                .map_err(vfs_error_to_io_error)?;
                        }
                        let (written, new_size) = if preserve_privs {
                            f.append_preserving_privs(src)
                        } else {
                            f.append(src)
                        }
                        .map_err(vfs_error_to_io_error)?;
                        if written != 0 {
                            *pos = new_size;
                            touch_file_modified_time_locked(f.location(), guard);
                        }
                        Ok(written)
                    })
                } else {
                    let (written, new_size) = if preserve_privs {
                        f.append_preserving_privs(src)
                    } else {
                        f.append(src)
                    }
                    .map_err(vfs_error_to_io_error)?;
                    if written != 0 {
                        *pos = new_size;
                        touch_file_modified_time_unlocked(f.location());
                    }
                    Ok(written)
                }
            } else {
                self.write_at(src, *pos)
                    .map_err(vfs_error_to_io_error)
                    .inspect(|n| {
                        *pos += *n as u64;
                    })
            }
        } else {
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
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    use axfs_ng_vfs::{
        DeviceId, DirEntry, FileNode, Filesystem, FilesystemOps, Metadata, MetadataUpdate,
        Mountpoint, NodeOps, NodePermission, NodeType, Reference, RegularFileOps, StatFs,
        WritebackPolicy,
    };

    use super::*;

    struct TestFilesystem {
        name: &'static str,
        readonly: bool,
    }

    static READONLY_TEST_FILESYSTEM: TestFilesystem = TestFilesystem {
        name: "readonly-file-drop-test",
        readonly: true,
    };

    static WRITABLE_TEST_FILESYSTEM: TestFilesystem = TestFilesystem {
        name: "writable-file-drop-test",
        readonly: false,
    };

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
        fn name(&self) -> &str {
            self.name
        }

        fn is_readonly(&self) -> bool {
            self.readonly
        }

        fn root_dir(&self) -> DirEntry {
            test_entry(Arc::new(MetadataTrackingTestFile::new(
                &READONLY_TEST_FILESYSTEM,
                Arc::new(TimestampTracker::default()),
            )))
        }

        fn stat(&self) -> VfsResult<StatFs> {
            Err(VfsError::InvalidInput)
        }
    }

    struct MetadataTrackingTestFile {
        filesystem: &'static dyn FilesystemOps,
        tracker: Arc<TimestampTracker>,
        times: std::sync::Mutex<(Duration, Duration, Duration)>,
        read_record_size: Option<usize>,
        packet_record: Option<Arc<std::sync::Mutex<alloc::vec::Vec<u8>>>>,
        allow_plain_writes: bool,
    }

    impl MetadataTrackingTestFile {
        fn new(filesystem: &'static dyn FilesystemOps, tracker: Arc<TimestampTracker>) -> Self {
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
            self.filesystem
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

        fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
            self.write_at(buf, 0).map(|count| (count, count as u64))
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

    #[test]
    fn readonly_file_read_skips_metadata_update() {
        let tracker = Arc::new(TimestampTracker::default());
        let filesystem = Filesystem::new(
            crate::filesystem_domain(),
            Arc::new(TestFilesystem {
                name: "readonly-file-read-test",
                readonly: true,
            }),
        );
        let mountpoint = Mountpoint::new_root(&filesystem);
        let location = Location::new(
            mountpoint,
            test_entry(Arc::new(MetadataTrackingTestFile::new(
                &READONLY_TEST_FILESYSTEM,
                tracker.clone(),
            ))),
        );

        let file = File::new(FileBackend::new_direct(location), FileFlags::READ);
        let mut byte = [0];
        assert_eq!(file.read(&mut byte[..]).unwrap(), 1);
        assert_eq!(tracker.total(), 0);
        drop(file);
        assert_eq!(tracker.total(), 0);
    }

    #[test]
    fn writable_file_read_updates_atime_immediately_and_not_on_drop() {
        let tracker = Arc::new(TimestampTracker::default());
        let filesystem = Filesystem::new(
            crate::filesystem_domain(),
            Arc::new(TestFilesystem {
                name: "writable-file-read-test",
                readonly: false,
            }),
        );
        let mountpoint = Mountpoint::new_root(&filesystem);
        let location = Location::new(
            mountpoint,
            test_entry(Arc::new(MetadataTrackingTestFile::new(
                &WRITABLE_TEST_FILESYSTEM,
                tracker.clone(),
            ))),
        );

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
        let tracker = Arc::new(TimestampTracker::default());
        let filesystem = Filesystem::new(
            crate::filesystem_domain(),
            Arc::new(TestFilesystem {
                name: "relatime-file-read-test",
                readonly: false,
            }),
        );
        let mountpoint = Mountpoint::new_root(&filesystem);
        mountpoint.set_mount_options(axfs_ng_vfs::MountOptions {
            atime: AtimePolicy::Relative,
            ..Default::default()
        });
        let node = Arc::new(MetadataTrackingTestFile::new(
            &WRITABLE_TEST_FILESYSTEM,
            tracker.clone(),
        ));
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
        mountpoint.set_mount_options(axfs_ng_vfs::MountOptions {
            atime: AtimePolicy::Strict,
            ..Default::default()
        });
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
        let tracker = Arc::new(TimestampTracker::default());
        let filesystem = Filesystem::new(
            crate::filesystem_domain(),
            Arc::new(TestFilesystem {
                name: "noatime-file-read-test",
                readonly: false,
            }),
        );
        let mountpoint = Mountpoint::new_root(&filesystem);
        mountpoint.set_mount_options(axfs_ng_vfs::MountOptions {
            atime: AtimePolicy::Never,
            ..Default::default()
        });
        let location = Location::new(
            mountpoint,
            test_entry(Arc::new(MetadataTrackingTestFile::new(
                &WRITABLE_TEST_FILESYSTEM,
                tracker.clone(),
            ))),
        );

        let file = File::new(FileBackend::new_direct(location), FileFlags::READ);
        let mut byte = [0];
        assert_eq!(file.read(&mut byte[..]).unwrap(), 1);
        drop(file);
        assert_eq!(tracker.total(), 0);
    }

    #[test]
    fn writable_file_write_and_truncate_update_mtime_only_without_drop_clobber() {
        let tracker = Arc::new(TimestampTracker::default());
        let filesystem = Filesystem::new(
            crate::filesystem_domain(),
            Arc::new(TestFilesystem {
                name: "writable-file-write-test",
                readonly: false,
            }),
        );
        let mut node = MetadataTrackingTestFile::new(&WRITABLE_TEST_FILESYSTEM, tracker.clone());
        node.allow_plain_writes = true;
        let location = Location::new(
            Mountpoint::new_root(&filesystem),
            test_entry(Arc::new(node)),
        );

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

    #[test]
    fn direct_read_preserves_progress_before_a_later_error() {
        let filesystem = Filesystem::new(
            crate::filesystem_domain(),
            Arc::new(TestFilesystem {
                name: "direct-read-progress-test",
                readonly: true,
            }),
        );
        let mut node = MetadataTrackingTestFile::new(
            &READONLY_TEST_FILESYSTEM,
            Arc::new(TimestampTracker::default()),
        );
        node.read_record_size = Some(32);
        let location = Location::new(
            Mountpoint::new_root(&filesystem),
            test_entry(Arc::new(node)),
        );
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
        let mut node = MetadataTrackingTestFile::new(
            &WRITABLE_TEST_FILESYSTEM,
            Arc::new(TimestampTracker::default()),
        );
        node.packet_record = Some(Arc::new(std::sync::Mutex::new(vec![3])));
        let filesystem = Filesystem::new(
            crate::filesystem_domain(),
            Arc::new(TestFilesystem {
                name: "packet-append-test",
                readonly: false,
            }),
        );
        let location = Location::new(
            Mountpoint::new_root(&filesystem),
            test_entry(Arc::new(node)),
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
        filesystem: &'static dyn FilesystemOps,
        mode: std::sync::Mutex<NodePermission>,
        data: std::sync::Mutex<alloc::vec::Vec<u8>>,
        fail_metadata: std::sync::Mutex<Option<VfsError>>,
        fail_update_metadata: std::sync::Mutex<Option<VfsError>>,
        writeback_policy: WritebackPolicy,
        backing_writes: AtomicUsize,
        mode_seen_on_backing_write: std::sync::Mutex<Option<NodePermission>>,
        race: std::sync::Mutex<Option<Arc<RaceScript>>>,
        lock_held_on_backing_write: std::sync::Mutex<Option<bool>>,
    }

    impl PrivClearingTestFile {
        fn new(
            filesystem: &'static dyn FilesystemOps,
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
                writeback_policy,
                backing_writes: AtomicUsize::new(0),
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
            self.filesystem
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

        fn set_len(&self, len: u64) -> VfsResult<()> {
            self.record_backing_write();
            let len = usize::try_from(len).map_err(|_| VfsError::FileTooLarge)?;
            self.data.lock().unwrap().resize(len, 0);
            Ok(())
        }

        fn operate_range(
            &self,
            _offset: u64,
            _len: u64,
            _operation: FileRangeOperation,
        ) -> VfsResult<()> {
            self.record_backing_write();
            Ok(())
        }
    }

    #[test]
    fn cached_modification_aborts_before_publishing_when_priv_clearing_fails() {
        let filesystem = Filesystem::new(
            crate::filesystem_domain(),
            Arc::new(TestFilesystem {
                name: "priv-clear-failure-test",
                readonly: false,
            }),
        );
        let setid_mode = NodePermission::from_bits_truncate(0o6755);
        let node = Arc::new(PrivClearingTestFile::new(
            &WRITABLE_TEST_FILESYSTEM,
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
        name: &'static str,
    ) -> (
        Arc<PrivClearingTestFile>,
        Location,
        File,
        crate::file::CachedFile,
    ) {
        let filesystem = Filesystem::new(
            crate::filesystem_domain(),
            Arc::new(TestFilesystem {
                name,
                readonly: false,
            }),
        );
        let setid_mode = NodePermission::from_bits_truncate(0o6755);
        let node = Arc::new(PrivClearingTestFile::new(
            &WRITABLE_TEST_FILESYSTEM,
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
}
