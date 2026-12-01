use alloc::sync::Arc;
#[cfg(test)]
use core::sync::atomic::AtomicUsize;
use core::sync::atomic::{AtomicU8, Ordering};

use ax_io::{SeekFrom, prelude::*};
use axfs_ng_vfs::{
    FileExtentMap, FileExtentTarget, FileRangeOperation, Location, NodeFlags, PreallocationMode,
    VfsError, VfsResult, path::Path,
};
use axpoll::{IoEvents, Pollable};

use super::{
    access::WriteAccess,
    open::{FileFlags, OpenOptions, OpenResult},
};
use crate::{fs_core::FsContext, os::sync::Mutex, vfs_error_to_io_error};

mod backend;
pub use backend::{FileBackend, OpenedFileIo};

/// Provides `std::fs::File`-like interface.
pub struct File {
    pub(super) write_access: Option<Arc<WriteAccess>>,
    inner: FileBackend,
    flags: AtomicU8,
    position: Option<Mutex<u64>>,
    access_flags: AtomicU8,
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
            inner,
            flags: AtomicU8::new(flags.bits()),
            position,
            access_flags: AtomicU8::new(0),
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

    /// Reads data from the current position, advancing the cursor.
    pub fn read(&self, dst: impl Write + IoBufMut) -> ax_io::Result<usize> {
        self.access_flags.fetch_or(1, Ordering::AcqRel);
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
        self.access_flags.fetch_or(3, Ordering::AcqRel);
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

fn needs_metadata_update_on_drop(location: &Location, access_flags: u8) -> bool {
    access_flags != 0 && !location.is_readonly()
}

#[cfg(test)]
static DROP_METADATA_UPDATE_ATTEMPTS: AtomicUsize = AtomicUsize::new(0);

impl Drop for File {
    fn drop(&mut self) {
        let flags = self.access_flags.load(Ordering::Acquire);
        if needs_metadata_update_on_drop(self.inner.location(), flags) {
            #[cfg(test)]
            DROP_METADATA_UPDATE_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
            let mut update = axfs_ng_vfs::MetadataUpdate::default();
            if flags & 1 != 0 {
                update.atime = Some(crate::os::wall_time());
            }
            if flags & 2 != 0 {
                update.mtime = Some(crate::os::wall_time());
            }
            if let Err(err) = self.inner.location().update_metadata(update) {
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

    static DROP_METADATA_UPDATE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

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
                Arc::new(AtomicUsize::new(0)),
            )))
        }

        fn stat(&self) -> VfsResult<StatFs> {
            Err(VfsError::InvalidInput)
        }
    }

    struct MetadataTrackingTestFile {
        filesystem: &'static dyn FilesystemOps,
        metadata_updates: Arc<AtomicUsize>,
        read_record_size: Option<usize>,
        open_sequence: Option<Arc<AtomicUsize>>,
        open_state: Option<Arc<AtomicUsize>>,
    }

    impl MetadataTrackingTestFile {
        fn new(filesystem: &'static dyn FilesystemOps, metadata_updates: Arc<AtomicUsize>) -> Self {
            Self {
                filesystem,
                metadata_updates,
                read_record_size: None,
                open_sequence: None,
                open_state: None,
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
                atime: Duration::ZERO,
                mtime: Duration::ZERO,
                ctime: Duration::ZERO,
            })
        }

        fn update_metadata(&self, _update: MetadataUpdate) -> VfsResult<()> {
            self.metadata_updates.fetch_add(1, Ordering::Relaxed);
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
            if self.read_record_size.is_some() || self.open_state.is_some() {
                NodeFlags::NON_CACHEABLE
            } else {
                NodeFlags::empty()
            }
        }
    }

    impl RegularFileOps for MetadataTrackingTestFile {
        fn open(&self) -> VfsResult<Option<FileNode>> {
            let Some(sequence) = &self.open_sequence else {
                return Ok(None);
            };
            let mut opened = Self::new(self.filesystem, self.metadata_updates.clone());
            opened.open_state = Some(Arc::new(AtomicUsize::new(
                sequence.fetch_add(1, Ordering::Relaxed) + 1,
            )));
            Ok(Some(FileNode::new(Arc::new(opened))))
        }

        fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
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
                *byte = self
                    .open_state
                    .as_ref()
                    .map_or(0, |state| state.load(Ordering::Relaxed) as u8);
                Ok(1)
            } else {
                Ok(0)
            }
        }

        fn write_at(&self, buf: &[u8], _offset: u64) -> VfsResult<usize> {
            if let Some(state) = &self.open_state {
                if let Some(byte) = buf.first() {
                    state.store(*byte as usize, Ordering::Relaxed);
                }
                Ok(buf.len())
            } else {
                Err(VfsError::ReadOnlyFilesystem)
            }
        }

        fn append(&self, _buf: &[u8]) -> VfsResult<(usize, u64)> {
            Err(VfsError::ReadOnlyFilesystem)
        }

        fn set_len(&self, _len: u64) -> VfsResult<()> {
            Err(VfsError::ReadOnlyFilesystem)
        }
    }

    fn test_entry(node: Arc<MetadataTrackingTestFile>) -> DirEntry {
        DirEntry::new_file(
            FileNode::new(node),
            NodeType::RegularFile,
            Reference::root(),
        )
    }

    #[cfg(feature = "vfs")]
    #[test]
    fn direct_opens_bind_io_state_without_replacing_location_identity() {
        let sequence = Arc::new(AtomicUsize::new(0));
        let mut factory =
            MetadataTrackingTestFile::new(&WRITABLE_TEST_FILESYSTEM, Arc::new(AtomicUsize::new(0)));
        factory.open_sequence = Some(sequence.clone());
        let filesystem = Filesystem::new(
            crate::filesystem_domain(),
            Arc::new(TestFilesystem {
                name: "per-open-file-test",
                readonly: false,
            }),
        );
        let location = Location::new(
            Mountpoint::new_root(&filesystem),
            test_entry(Arc::new(factory)),
        );
        let open = || {
            OpenOptions::new()
                .read(true)
                .write(true)
                .open_loc(location.clone())
                .unwrap()
                .into_file()
                .unwrap()
        };
        let first = open();
        let second = open();
        assert_eq!(sequence.load(Ordering::Relaxed), 2);
        assert!(Arc::ptr_eq(
            first.location().entry().as_file().unwrap().inner(),
            location.entry().as_file().unwrap().inner()
        ));
        assert_eq!(
            first.location().metadata().unwrap().inode,
            second.location().metadata().unwrap().inode
        );
        first.write_at(&[42][..], 0).unwrap();
        let shared = first.backend().unwrap().clone();
        let mut byte = [0];
        shared.read_at(&mut byte[..], 0).unwrap();
        assert_eq!(byte, [42]);
        second.read_at(&mut byte[..], 0).unwrap();
        assert_eq!(byte, [2]);
        let path = OpenOptions::new()
            .read(true)
            .path(true)
            .open_loc(location)
            .unwrap()
            .into_file()
            .unwrap();
        assert!(path.is_path());
        assert_eq!(sequence.load(Ordering::Relaxed), 2);
        let FileBackend::OpenedRegular { operations, .. } = &shared else {
            panic!("regular open must retain bound operations");
        };
        let opened = operations
            .inner()
            .clone()
            .into_any()
            .downcast::<MetadataTrackingTestFile>()
            .unwrap();
        let state = Arc::downgrade(opened.open_state.as_ref().unwrap());
        drop(opened);
        drop(first);
        assert!(state.upgrade().is_some());
        drop(shared);
        assert!(state.upgrade().is_none());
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
        let metadata_updates = Arc::new(AtomicUsize::new(0));
        let filesystem = Filesystem::new(
            crate::filesystem_domain(),
            Arc::new(TestFilesystem {
                name: "readonly-file-drop-test",
                readonly: true,
            }),
        );
        let mountpoint = Mountpoint::new_root(&filesystem);
        let location = Location::new(
            mountpoint,
            test_entry(Arc::new(MetadataTrackingTestFile::new(
                &READONLY_TEST_FILESYSTEM,
                metadata_updates.clone(),
            ))),
        );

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
        let metadata_updates = Arc::new(AtomicUsize::new(0));
        let filesystem = Filesystem::new(
            crate::filesystem_domain(),
            Arc::new(TestFilesystem {
                name: "writable-file-drop-test",
                readonly: false,
            }),
        );
        let mountpoint = Mountpoint::new_root(&filesystem);
        let location = Location::new(
            mountpoint,
            test_entry(Arc::new(MetadataTrackingTestFile::new(
                &WRITABLE_TEST_FILESYSTEM,
                metadata_updates.clone(),
            ))),
        );

        let file = File::new(FileBackend::new_direct(location), FileFlags::READ);
        let mut byte = [0];
        assert_eq!(file.read(&mut byte[..]).unwrap(), 1);
        drop(file);

        assert_eq!(metadata_updates.load(Ordering::Relaxed), 1);
        assert_eq!(DROP_METADATA_UPDATE_ATTEMPTS.load(Ordering::Relaxed), 1);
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
        let mut node =
            MetadataTrackingTestFile::new(&READONLY_TEST_FILESYSTEM, Arc::new(AtomicUsize::new(0)));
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
}
