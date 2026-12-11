use alloc::sync::Arc;
use core::sync::atomic::{AtomicU8, Ordering};

use ax_io::{SeekFrom, prelude::*};
use axfs_ng_vfs::{
    AtimePolicy, FileExtentMap, FileExtentTarget, FileRangeOperation, Location, MetadataUpdate,
    NodeFlags, NodePermission, NodeType, PreallocationMode, VfsError, VfsResult, path::Path,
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

pub(crate) fn touch_file_modified(location: &Location, clear_setid: bool) {
    if location.is_readonly() {
        return;
    }
    let mode = if clear_setid && location.node_type() == NodeType::RegularFile {
        location.metadata().ok().and_then(|meta| {
            let mut updated = meta.mode;
            updated.remove(NodePermission::SET_UID);
            if updated.contains(NodePermission::GROUP_EXEC) {
                updated.remove(NodePermission::SET_GID);
            }
            (updated.bits() != meta.mode.bits()).then_some(updated)
        })
    } else {
        None
    };
    if let Err(err) = location.update_metadata(MetadataUpdate {
        mode,
        mtime: Some(crate::os::wall_time()),
        ..Default::default()
    }) {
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
        let location = self.inner.location();
        if !Self::should_touch_atime(location, now) {
            return;
        }
        if let Err(err) = location.touch_atime(now) {
            warn!("Failed to update file atime: {err:?}");
        }
    }

    fn touch_atime(&self) {
        self.touch_atime_at(crate::os::wall_time());
    }

    fn touch_modified(&self) {
        touch_file_modified(self.inner.location(), true);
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
        let written = self.access(FileFlags::WRITE)?.write_at(src, offset)?;
        if written > 0 {
            self.touch_modified();
        }
        Ok(written)
    }

    /// Truncates or extends the file to `len` bytes.
    pub fn set_len(&self, len: u64) -> VfsResult<()> {
        self.access(FileFlags::WRITE)?.set_len(len)?;
        self.touch_modified();
        Ok(())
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
            .operate_range(offset, len, operation)?;
        self.touch_modified();
        Ok(())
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
                let (written, new_size) = f.append(src).map_err(vfs_error_to_io_error)?;
                if written != 0 {
                    *pos = new_size;
                    self.touch_modified();
                }
                Ok(written)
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
}
