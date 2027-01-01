//! `std::fs`-style file and directory operations over the VFS.

use alloc::{string::String, vec::Vec};

use ax_io::{Seek, SeekFrom};
use axfs_ng_vfs::{
    FileRangeOperation, FileTime, Location, Metadata, NodePermission, NodeType, PinnedLocation,
    PreallocationMode, TimeUpdate, VfsError, VfsResult,
};
use axpoll::{IoEvents, Query, Readiness};

use crate::{
    fs_core::ReadDir,
    highlevel::{File as CoreFile, OpenOptions as CoreOpenOptions, OpenResult, current_fs_context},
    io_error_to_vfs_error,
};

/// Classification of a filesystem node.
pub type FileType = NodeType;
/// Permission bitmask for a filesystem node.
pub type FilePerm = NodePermission;
/// Snapshot of filesystem node metadata.
pub type FileAttr = Metadata;

/// Convenience predicates for [`FileType`].
pub trait FileTypeExt {
    /// Returns whether this type is a directory.
    fn is_dir(&self) -> bool;
    /// Returns whether this type is a regular file.
    fn is_file(&self) -> bool;
    /// Returns whether this type is a symbolic link.
    fn is_symlink(&self) -> bool;
    /// Returns whether this type is a character device.
    fn is_char_device(&self) -> bool;
    /// Returns whether this type is a block device.
    fn is_block_device(&self) -> bool;
    /// Returns whether this type is a FIFO.
    fn is_fifo(&self) -> bool;
    /// Returns whether this type is a socket.
    fn is_socket(&self) -> bool;
}

impl FileTypeExt for FileType {
    fn is_dir(&self) -> bool {
        matches!(self, FileType::Directory)
    }

    fn is_file(&self) -> bool {
        matches!(self, FileType::RegularFile)
    }

    fn is_symlink(&self) -> bool {
        matches!(self, FileType::Symlink)
    }

    fn is_char_device(&self) -> bool {
        matches!(self, FileType::CharacterDevice)
    }

    fn is_block_device(&self) -> bool {
        matches!(self, FileType::BlockDevice)
    }

    fn is_fifo(&self) -> bool {
        matches!(self, FileType::Fifo)
    }

    fn is_socket(&self) -> bool {
        matches!(self, FileType::Socket)
    }
}

/// Convenience accessors for [`FilePerm`] permission bits.
pub trait FilePermExt {
    /// Returns the permission bitmask as a numeric mode.
    fn mode(&self) -> u32;
}

impl FilePermExt for FilePerm {
    fn mode(&self) -> u32 {
        self.bits() as u32
    }
}

/// A materialized directory entry returned by [`Directory::read_dir`].
#[derive(Clone, Debug)]
pub struct DirEntry {
    name: String,
    ty: FileType,
    ino: u64,
    next_offset: u64,
}

impl Default for DirEntry {
    fn default() -> Self {
        Self {
            name: String::new(),
            ty: FileType::Unknown,
            ino: 0,
            next_offset: 0,
        }
    }
}

impl DirEntry {
    /// Creates an empty placeholder entry.
    ///
    /// Its name is empty, its type is [`NodeType::Unknown`], and its inode and
    /// next offset are zero.
    pub const fn empty() -> Self {
        Self {
            name: String::new(),
            ty: FileType::Unknown,
            ino: 0,
            next_offset: 0,
        }
    }

    /// Returns the entry's file name without any parent path component.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the entry's file name as raw UTF-8 bytes.
    pub fn name_as_bytes(&self) -> &[u8] {
        self.name.as_bytes()
    }

    /// Returns the entry's filesystem node type.
    pub const fn entry_type(&self) -> FileType {
        self.ty
    }

    /// Returns the inode number of the entry.
    pub const fn inode(&self) -> u64 {
        self.ino
    }

    /// Linux-visible position of the next directory entry.
    pub const fn next_offset(&self) -> u64 {
        self.next_offset
    }
}

/// Builder for the access and creation flags used to open a path.
#[derive(Clone, Debug)]
pub struct OpenOptions {
    read: bool,
    write: bool,
    append: bool,
    truncate: bool,
    create: bool,
    create_new: bool,
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl OpenOptions {
    /// Creates a new option set with every flag disabled.
    pub const fn new() -> Self {
        Self {
            read: false,
            write: false,
            append: false,
            truncate: false,
            create: false,
            create_new: false,
        }
    }

    /// Enables or disables read access.
    pub fn read(&mut self, read: bool) {
        self.read = read;
    }

    /// Enables or disables write access.
    pub fn write(&mut self, write: bool) {
        self.write = write;
    }

    /// Enables or disables append mode.
    pub fn append(&mut self, append: bool) {
        self.append = append;
    }

    /// Enables or disables truncation when opening an existing file.
    pub fn truncate(&mut self, truncate: bool) {
        self.truncate = truncate;
    }

    /// Enables or disables creation when the path does not exist.
    pub fn create(&mut self, create: bool) {
        self.create = create;
    }

    /// Enables or disables exclusive creation.
    ///
    /// When enabled, opening an existing path fails instead of reusing it.
    pub fn create_new(&mut self, create_new: bool) {
        self.create_new = create_new;
    }

    fn to_core(&self) -> CoreOpenOptions {
        let mut options = CoreOpenOptions::new();
        options
            .read(self.read)
            .write(self.write)
            .append(self.append)
            .truncate(self.truncate)
            .create(self.create)
            .create_new(self.create_new);
        options
    }
}

/// An opened file with a cursor for sequential I/O.
pub struct File {
    inner: CoreFile,
}

impl Readiness for File {
    fn poll_ready(&self, q: &mut Query<'_>) -> IoEvents {
        self.inner.poll_ready(q)
    }
}

impl File {
    /// Opens the file at `path` using `opts`.
    ///
    /// Relative paths are resolved from the current working directory. Fails
    /// when the path does not resolve to a file or the requested access is
    /// rejected by the filesystem.
    pub fn open(path: &str, opts: &OpenOptions) -> VfsResult<Self> {
        let fs_context = current_fs_context();
        let context = fs_context.lock().clone();
        let inner = opts.to_core().open(&context, path)?;
        Ok(Self {
            inner: inner.into_file()?,
        })
    }

    /// Opens an asynchronous file without holding the current context lock.
    pub async fn open_async(path: &str, opts: &OpenOptions) -> VfsResult<Self> {
        let context = current_fs_context().lock().clone();
        let inner = opts
            .to_core()
            .open_async(&context, path)
            .await?
            .into_file()?;
        Ok(Self { inner })
    }

    /// Reads at the cursor and advances by the successful count.
    pub async fn read_async(&mut self, buf: &mut [u8]) -> VfsResult<usize> {
        self.inner.read_async(buf).await
    }

    /// Reads without moving the cursor.
    pub async fn read_at_async(&self, offset: u64, buf: &mut [u8]) -> VfsResult<usize> {
        self.inner.read_at_async(buf, offset).await
    }

    /// Writes at the cursor or appends if requested at open.
    pub async fn write_async(&mut self, buf: &[u8]) -> VfsResult<usize> {
        self.inner.write_async(buf).await
    }

    /// Writes without moving the cursor.
    pub async fn write_at_async(&self, offset: u64, buf: &[u8]) -> VfsResult<usize> {
        self.inner.write_at_async(buf, offset).await
    }

    /// Synchronizes data and metadata.
    pub async fn flush_async(&self) -> VfsResult {
        self.inner.sync_async(false).await
    }

    /// Truncates or extends the open file.
    pub async fn truncate_async(&self, size: u64) -> VfsResult {
        self.inner.set_len_async(size).await
    }

    /// Returns attributes of the retained file.
    pub async fn get_attr_async(&self) -> VfsResult<FileAttr> {
        self.inner.location().metadata_async().await
    }

    /// Truncates or extends the file to `size` bytes.
    pub fn truncate(&self, size: u64) -> VfsResult {
        self.inner.set_len(size)?;
        Ok(())
    }

    /// Reserves backing storage for `len` bytes starting at `offset`.
    ///
    /// The exact allocation behavior is selected by `mode`.
    pub fn preallocate(&self, offset: u64, len: u64, mode: PreallocationMode) -> VfsResult {
        self.inner.preallocate(offset, len, mode)
    }

    /// Applies a storage or mapping operation to the specified byte range.
    pub fn operate_range(&self, offset: u64, len: u64, operation: FileRangeOperation) -> VfsResult {
        self.inner.operate_range(offset, len, operation)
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
        self.inner.operate_range_async(offset, len, operation).await
    }

    /// Reads bytes at the current cursor and advances it by the number read.
    pub fn read(&mut self, buf: &mut [u8]) -> VfsResult<usize> {
        self.inner.read(buf).map_err(io_error_to_vfs_error)
    }

    /// Reads bytes at an explicit byte offset without changing the cursor.
    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> VfsResult<usize> {
        self.inner.read_at(buf, offset)
    }

    /// Writes bytes at the current cursor and advances it by the number written.
    ///
    /// In append mode, the write targets the current end of file instead.
    pub fn write(&mut self, buf: &[u8]) -> VfsResult<usize> {
        self.inner.write(buf).map_err(io_error_to_vfs_error)
    }

    /// Writes bytes at an explicit byte offset without changing the cursor.
    pub fn write_at(&self, offset: u64, buf: &[u8]) -> VfsResult<usize> {
        self.inner.write_at(buf, offset)
    }

    /// Flushes file data and metadata to the backing store.
    pub fn flush(&self) -> VfsResult {
        self.inner.sync(false)?;
        Ok(())
    }

    /// Moves the file cursor according to `pos` and returns the new offset.
    pub fn seek(&mut self, pos: SeekFrom) -> VfsResult<u64> {
        (&self.inner).seek(pos).map_err(io_error_to_vfs_error)
    }

    /// Returns metadata for the opened file.
    pub fn get_attr(&self) -> VfsResult<FileAttr> {
        self.inner.location().metadata()
    }

    /// Updates the access and modification times according to `atime` and `mtime`.
    ///
    /// Delegates to [`Location::set_times_with`] so double-[`TimeUpdate::Omit`]
    /// is a no-op and any non-omitted update samples the wall clock once to set
    /// `TimeUpdate::Now` targets and `ctime` atomically under the inode lock.
    ///
    /// # Errors
    ///
    /// Returns the underlying filesystem error when metadata cannot be updated.
    pub fn set_times(&self, atime: TimeUpdate, mtime: TimeUpdate) -> VfsResult {
        self.inner.location().set_times_with(
            atime,
            mtime,
            |_| Ok(()),
            || FileTime::from_duration_saturating(crate::os::wall_time()),
        )
    }
}

/// Result of opening a path through [`open_at`].
pub enum OpenEntry {
    /// Opened regular file or character/block/FIFO node.
    File(
        /// The opened file handle.
        File,
    ),
    /// Opened directory handle.
    Directory(
        /// The open directory handle.
        Directory,
    ),
}

/// Immutable, cloneable handle to an open VFS directory.
#[derive(Clone)]
pub struct DirHandle(PinnedLocation);

impl DirHandle {
    pub(crate) fn location(&self) -> &Location {
        &self.0
    }
}

/// Opens a file or directory relative to `dir` (or the current working directory when `None`).
pub fn open_at(
    dir: Option<&DirHandle>,
    path: &str,
    opts: &OpenOptions,
    directory_only: bool,
) -> VfsResult<OpenEntry> {
    let mut core_opts = opts.to_core();
    core_opts.directory(directory_only);
    let result = crate::api::with_at_context(dir, path, |ctx| core_opts.open(ctx, path))?;
    match result {
        OpenResult::File(inner) => Ok(OpenEntry::File(File { inner })),
        OpenResult::Dir(location) => Ok(OpenEntry::Directory(Directory::from_pinned(location)?)),
    }
}

/// An open directory whose entries are materialized for cursor-based reads.
pub struct Directory {
    location: PinnedLocation,
    entries: Vec<DirEntry>,
    cursor: usize,
}

impl Directory {
    /// Opens the directory at `path` with read-only options.
    ///
    /// Only `opts.read` may be enabled; any write, append, truncate, or create
    /// flag causes [`VfsError::InvalidInput`]. The directory's entries are
    /// materialized into the returned handle.
    pub fn open_dir(path: &str, opts: &OpenOptions) -> VfsResult<Self> {
        Self::validate_options(opts)?;
        let context = current_fs_context().lock().clone();
        let mut options = opts.to_core();
        options.directory(true);
        match options.open(&context, path)? {
            OpenResult::Dir(pin) => Self::from_pinned(pin),
            OpenResult::File(_) => Err(VfsError::NotADirectory),
        }
    }

    fn validate_options(opts: &OpenOptions) -> VfsResult {
        if !opts.read
            || opts.write
            || opts.append
            || opts.truncate
            || opts.create
            || opts.create_new
        {
            return Err(VfsError::InvalidInput);
        }
        Ok(())
    }

    /// Materializes one directory using the backend's continuation cookies.
    pub async fn open_dir_async(path: &str, opts: &OpenOptions) -> VfsResult<Self> {
        Self::validate_options(opts)?;
        let context = current_fs_context().lock().clone();
        let OpenResult::Dir(location) = opts
            .to_core()
            .directory(true)
            .open_async(&context, path)
            .await?
        else {
            return Err(VfsError::NotADirectory);
        };
        let mut cursor = axfs_ng_vfs::DirectoryCursor::START;
        let mut entries = Vec::new();
        loop {
            let start = cursor;
            let mut invalid = false;
            let count = location
                .read_dir_async(
                    start,
                    &mut |name: &[u8], ino, ty, next: axfs_ng_vfs::DirectoryCursor| {
                        let Ok(name) = core::str::from_utf8(name) else {
                            invalid = true;
                            return false;
                        };
                        entries.push(DirEntry {
                            name: name.into(),
                            ty,
                            ino,
                            next_offset: next.offset(),
                        });
                        cursor = next;
                        true
                    },
                )
                .await?;
            if invalid {
                return Err(VfsError::InvalidData);
            }
            if count == 0 {
                break;
            }
            if start == cursor {
                return Err(VfsError::Io);
            }
        }
        Ok(Self {
            location,
            entries,
            cursor: 0,
        })
    }

    pub(crate) fn from_pinned(location: PinnedLocation) -> VfsResult<Self> {
        location.check_is_dir()?;
        let mut entries = Vec::new();
        for entry in ReadDir::from_location(location.location().clone())? {
            let entry = entry?;
            entries.push(DirEntry {
                name: entry.name,
                ty: entry.node_type,
                ino: entry.ino,
                next_offset: entry.offset,
            });
        }
        Ok(Self {
            location,
            entries,
            cursor: 0,
        })
    }

    /// Returns metadata for the underlying directory object.
    pub fn get_attr(&self) -> VfsResult<FileAttr> {
        self.location.metadata()
    }

    /// Returns a cloneable handle to the underlying VFS directory location.
    pub fn dir_handle(&self) -> DirHandle {
        DirHandle(self.location.clone())
    }

    /// Copies up to `dirents.len()` entries into `dirents` and advances the cursor.
    ///
    /// Returns the number of entries written, which is zero at end of directory.
    pub fn read_dir(&mut self, dirents: &mut [DirEntry]) -> VfsResult<usize> {
        let mut count = 0;
        for slot in dirents.iter_mut() {
            let Some(entry) = self.entries.get(self.cursor).cloned() else {
                break;
            };
            *slot = entry;
            self.cursor += 1;
            count += 1;
        }
        Ok(count)
    }

    /// Returns the next entry without advancing the open-directory position.
    pub fn peek_dir_entry(&self) -> Option<&DirEntry> {
        self.entries.get(self.cursor)
    }

    /// Commits one successfully consumed entry.
    pub fn advance_dir_entry(&mut self) {
        if self.cursor < self.entries.len() {
            self.cursor += 1;
        }
    }

    /// Seeks the materialized directory view by its visible directory cookie.
    pub fn seek(&mut self, pos: SeekFrom) -> VfsResult<u64> {
        let current = self.current_offset();
        let end = self.entries.last().map_or(0, DirEntry::next_offset);
        let target = match pos {
            SeekFrom::Start(offset) => offset,
            SeekFrom::Current(delta) => current
                .checked_add_signed(delta)
                .ok_or(VfsError::InvalidInput)?,
            SeekFrom::End(delta) => end
                .checked_add_signed(delta)
                .ok_or(VfsError::InvalidInput)?,
        };
        self.cursor = if target == 0 {
            0
        } else {
            (0..self.entries.len())
                .find(|&index| {
                    let current = if index == 0 {
                        0
                    } else {
                        self.entries[index - 1].next_offset
                    };
                    current >= target
                })
                .unwrap_or(self.entries.len())
        };
        Ok(target)
    }

    fn current_offset(&self) -> u64 {
        self.cursor
            .checked_sub(1)
            .and_then(|index| self.entries.get(index))
            .map_or(0, DirEntry::next_offset)
    }
}

/// Convenience accessors for [`FileAttr`] metadata.
pub trait FileAttrExt {
    /// Returns the node's file type.
    fn file_type(&self) -> FileType;
    /// Returns the node's permission bitmask.
    fn perm(&self) -> FilePerm;
    /// Returns the node's size in bytes.
    fn size(&self) -> u64;
    /// Returns the storage allocated to the node in 512-byte units.
    fn blocks(&self) -> u64;
}

impl FileAttrExt for FileAttr {
    fn file_type(&self) -> FileType {
        self.node_type
    }

    fn perm(&self) -> FilePerm {
        self.mode
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn blocks(&self) -> u64 {
        self.blocks
    }
}

#[cfg(test)]
mod directory_tests {
    use alloc::vec;

    use super::*;

    fn entry(name: &str, next_offset: u64) -> DirEntry {
        DirEntry {
            name: name.into(),
            ty: FileType::RegularFile,
            ino: 1,
            next_offset,
        }
    }

    fn test_location() -> PinnedLocation {
        PinnedLocation::new(
            axfs_ng_vfs::Mountpoint::new_root(&crate::test_memory::tmpfs()).root_location(),
        )
        .unwrap()
    }

    #[test]
    fn peek_does_not_advance_until_output_is_committed() {
        let mut directory = Directory {
            location: test_location(),
            entries: vec![entry("first", 1), entry("second", 2)],
            cursor: 0,
        };

        assert_eq!(
            directory.peek_dir_entry().map(DirEntry::name),
            Some("first")
        );
        assert_eq!(
            directory.peek_dir_entry().map(DirEntry::name),
            Some("first")
        );
        directory.advance_dir_entry();
        assert_eq!(
            directory.peek_dir_entry().map(DirEntry::name),
            Some("second")
        );
    }

    #[test]
    fn seek_to_shared_htree_cookie_restarts_the_collision_chain() {
        let mut directory = Directory {
            location: test_location(),
            entries: vec![
                entry("before", 10),
                entry("collision-a", 10),
                entry("collision-b", 20),
                entry("after", 30),
            ],
            cursor: 4,
        };

        assert_eq!(directory.seek(SeekFrom::Start(10)), Ok(10));
        assert_eq!(
            directory.peek_dir_entry().map(DirEntry::name),
            Some("collision-a")
        );
        directory.advance_dir_entry();
        assert_eq!(
            directory.peek_dir_entry().map(DirEntry::name),
            Some("collision-b")
        );
    }
}
