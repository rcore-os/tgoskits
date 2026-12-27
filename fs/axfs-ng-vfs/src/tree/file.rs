use alloc::{borrow::Cow, string::String, sync::Arc, vec::Vec};
use core::{any::Any, cmp::Ordering};

use ax_sync::Mutex;
use inherit_methods_macro::inherit_methods;

use super::fs::{SimpleFs, SimpleFsNode};
use crate::{
    FileNode, FileTime, FilesystemOps, InodeLock, Metadata, MetadataUpdate, NodeFlags, NodeOps,
    NodePermission, NodeType, OpenAccess, RawSpinLock, RegularFileOps, SymlinkOps, TypeMap,
    VfsError, VfsResult,
};

/// Operations for a simple file.
pub trait SimpleFileOps: Send + Sync + 'static {
    /// Reads all content in the file.
    fn read_all(&self) -> VfsResult<Cow<'_, [u8]>>;
    /// Replaces the file's content with `data`.
    fn write_all(&self, _data: &[u8]) -> VfsResult<()> {
        Err(VfsError::BadFileDescriptor)
    }
}

/// Type representing operation applied to a simple file.
pub enum SimpleFileOperation<'a> {
    /// Reading the file's content
    Read,
    /// Replacing the file's content
    Write(&'a [u8]),
}

/// A wrapper that implements [`SimpleFileOps`] for `Fn(SimpleFileOperation) ->
/// VfsResult<Option<impl Into<Vec<u8>>>>`.
pub struct RwFile<F>(F);

impl<F, R> RwFile<F>
where
    F: Fn(SimpleFileOperation) -> VfsResult<Option<R>> + Send + Sync,
    R: Into<Vec<u8>>,
{
    /// Creates a new `RwFile`.
    pub fn new(imp: F) -> Self {
        Self(imp)
    }
}

impl<F, R> SimpleFileOps for RwFile<F>
where
    F: Fn(SimpleFileOperation) -> VfsResult<Option<R>> + Send + Sync + 'static,
    R: Into<Vec<u8>>,
{
    fn read_all(&self) -> VfsResult<Cow<'_, [u8]>> {
        (self.0)(SimpleFileOperation::Read).map(|it| Cow::Owned(it.unwrap().into()))
    }

    fn write_all(&self, data: &[u8]) -> VfsResult<()> {
        (self.0)(SimpleFileOperation::Write(data)).map(|_| ())
    }
}

/// Converts a static file value into bytes for [`SimpleFileOps`] closures.
pub trait SimpleFileContent {
    /// Converts the content into bytes.
    fn into_content(self) -> Cow<'static, [u8]>;
}

impl SimpleFileContent for Vec<u8> {
    fn into_content(self) -> Cow<'static, [u8]> {
        Cow::Owned(self)
    }
}

impl SimpleFileContent for String {
    fn into_content(self) -> Cow<'static, [u8]> {
        Cow::Owned(self.into_bytes())
    }
}

impl SimpleFileContent for &'static str {
    fn into_content(self) -> Cow<'static, [u8]> {
        Cow::Borrowed(self.as_bytes())
    }
}

impl SimpleFileContent for &'static [u8] {
    fn into_content(self) -> Cow<'static, [u8]> {
        Cow::Borrowed(self)
    }
}

impl<F, R> SimpleFileOps for F
where
    F: Fn() -> VfsResult<R> + Send + Sync + 'static,
    R: SimpleFileContent,
{
    fn read_all(&self) -> VfsResult<Cow<'_, [u8]>> {
        Ok((self)()?.into_content())
    }
}

/// A symbolic link whose target can be computed at lookup time.
pub struct SimpleSymlink {
    node: SimpleFsNode,
    ops: Arc<dyn SimpleFileOps>,
    inode_data: Option<RawSpinLock<TypeMap>>,
}

impl SimpleSymlink {
    /// Creates a symbolic link whose UTF-8 target is produced by `target`.
    pub fn new(fs: Arc<SimpleFs>, target: impl SimpleFileOps) -> Arc<Self> {
        Self::new_with_inode_data(fs, target, None)
    }

    /// Creates a link carrying caller-owned node data alongside its text.
    pub fn new_with_data(
        fs: Arc<SimpleFs>,
        target: impl SimpleFileOps,
        data: impl Any + Send + Sync,
    ) -> Arc<Self> {
        let mut inode_data = TypeMap::new();
        inode_data.insert(data);
        Self::new_with_inode_data(fs, target, Some(RawSpinLock::new_initialized(inode_data)))
    }

    fn new_with_inode_data(
        fs: Arc<SimpleFs>,
        target: impl SimpleFileOps,
        inode_data: Option<RawSpinLock<TypeMap>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            node: SimpleFsNode::new(fs, NodeType::Symlink, NodePermission::default()),
            ops: Arc::new(target),
            inode_data,
        })
    }
}

#[inherit_methods(from = "self.node")]
impl NodeOps for SimpleSymlink {
    fn inode(&self) -> u64;
    fn metadata(&self) -> VfsResult<Metadata>;
    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()>;
    fn filesystem(&self) -> &dyn FilesystemOps;
    fn sync(&self, data_only: bool) -> VfsResult<()>;
    fn metadata_lock(&self) -> Option<&InodeLock>;

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }

    fn inode_user_data(&self) -> Option<&RawSpinLock<TypeMap>> {
        self.inode_data.as_ref()
    }

    fn len(&self) -> VfsResult<u64> {
        Ok(self.ops.read_all()?.len() as u64)
    }
}

impl SymlinkOps for SimpleSymlink {
    fn read_link(&self) -> VfsResult<String> {
        String::from_utf8(self.ops.read_all()?.into_owned()).map_err(|_| VfsError::InvalidData)
    }
}

/// A simple file.
pub struct SimpleFile {
    node: SimpleFsNode,
    ops: Arc<dyn SimpleFileOps>,
    inode_data: Option<RawSpinLock<TypeMap>>,
}

impl SimpleFile {
    /// Creates a simple file from given file operations.
    pub fn new_regular(fs: Arc<SimpleFs>, ops: impl SimpleFileOps) -> Arc<Self> {
        let node = SimpleFsNode::new(fs, NodeType::RegularFile, NodePermission::default());
        Arc::new(Self {
            node,
            ops: Arc::new(ops),
            inode_data: None,
        })
    }

    /// Creates a regular inode with caller-owned state shared by its dentries.
    pub fn new_regular_with_data(
        fs: Arc<SimpleFs>,
        ops: impl SimpleFileOps,
        data: impl Any + Send + Sync,
    ) -> Arc<Self> {
        let mut inode_data = TypeMap::new();
        inode_data.insert(data);
        Arc::new(Self {
            node: SimpleFsNode::new(fs, NodeType::RegularFile, NodePermission::default()),
            ops: Arc::new(ops),
            inode_data: Some(RawSpinLock::new_initialized(inode_data)),
        })
    }

    /// Overwrite the node's stored ownership, permission bits and timestamps.
    /// Pseudo-filesystems that back a real kernel object (e.g. `/dev/mqueue`,
    /// whose files carry the owning queue's `i_mode`/`i_uid`/`i_gid` and inode
    /// times) use this to report those instead of the defaults. The node's
    /// `size` still comes from the live content length.
    pub fn set_attrs(
        &self,
        mode: NodePermission,
        uid: u32,
        gid: u32,
        atime: FileTime,
        mtime: FileTime,
        ctime: FileTime,
    ) {
        let mut metadata = self.node.metadata.lock_irqsave();
        metadata.mode = mode;
        metadata.uid = uid;
        metadata.gid = gid;
        metadata.atime = atime;
        metadata.mtime = mtime;
        metadata.ctime = ctime;
    }

    /// Report a fixed `st_size` from `stat` instead of the live content length.
    /// For pseudo files that mirror a kernel object whose inode size is a fixed
    /// documented width (e.g. `/dev/mqueue/<name>` = `FILENT_SIZE` 80), so
    /// `stat` matches Linux regardless of the current status-line length.
    ///
    /// Stored on the node's metadata because `stat` reads the size through
    /// [`SimpleFsNode::metadata`], which now honors a non-zero stored size
    /// instead of always recomputing from the live content length.
    pub fn set_fixed_size(&self, size: u64) {
        self.node.metadata.lock_irqsave().size = size;
    }
}

#[inherit_methods(from = "self.node")]
impl NodeOps for SimpleFile {
    fn inode(&self) -> u64;

    fn metadata(&self) -> VfsResult<Metadata>;

    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()>;

    fn filesystem(&self) -> &dyn FilesystemOps;

    fn sync(&self, data_only: bool) -> VfsResult<()>;

    fn metadata_lock(&self) -> Option<&InodeLock>;

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }

    fn inode_user_data(&self) -> Option<&RawSpinLock<TypeMap>> {
        self.inode_data.as_ref()
    }

    fn len(&self) -> VfsResult<u64> {
        Ok(self.ops.read_all()?.len() as u64)
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE
    }
}

impl RegularFileOps for SimpleFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        let data = self.ops.read_all()?;
        if offset >= data.len() as u64 {
            return Ok(0);
        }
        let data = &data[offset as usize..];
        let read = data.len().min(buf.len());
        buf[..read].copy_from_slice(&data[..read]);
        Ok(read)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        let data = self.ops.read_all()?;
        if offset == 0 && buf.len() >= data.len() {
            self.ops.write_all(buf)?;
            return Ok(buf.len());
        }
        let mut data = data.to_vec();
        let end_pos = offset + buf.len() as u64;
        if end_pos > data.len() as u64 {
            data.resize(end_pos as usize, 0);
        }
        data[offset as usize..end_pos as usize].copy_from_slice(buf);
        self.ops.write_all(&data)?;
        Ok(buf.len())
    }

    fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
        let mut data = self.ops.read_all()?.to_vec();
        data.extend_from_slice(buf);
        self.ops.write_all(&data)?;
        Ok((buf.len(), data.len() as u64))
    }

    fn set_len(&self, len: u64) -> VfsResult<()> {
        let data = self.ops.read_all()?;
        match len.cmp(&(data.len() as u64)) {
            Ordering::Less => self.ops.write_all(&data[..len as usize]),
            Ordering::Greater => {
                let mut data = data.to_vec();
                data.resize(len as usize, 0);
                self.ops.write_all(&data)
            }
            _ => Ok(()),
        }
    }
}

/// A special file that directly implements file operations without caching content in the kernel.
/// It is used for files in procfs and debugfs that need to reflect real-time data.
pub struct SpecialFsFile<T: DirectRwFsFileOps> {
    node: Arc<SimpleFsNode>,
    ops: T,
}

/// Direct, uncached positioned I/O for a pseudo-filesystem file.
///
/// The operations are invoked on every read or write so the file can expose
/// live kernel state without storing a cached content buffer.
pub trait DirectRwFsFileOps: Send + Sync + 'static {
    /// Returns the I/O semantics of these operations, including record boundaries.
    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE
    }

    /// Captures state for a new open description, retaining the inode metadata.
    fn open(&self, _access: OpenAccess) -> VfsResult<Option<Self>>
    where
        Self: Sized,
    {
        Ok(None)
    }

    /// Returns whether `SEEK_END` is accepted for this file.
    ///
    /// Sequential files (e.g. Linux `seq_file`) reject `SEEK_END` with
    /// `EINVAL`; the default is `true`.
    fn supports_seek_end(&self) -> bool {
        true
    }

    /// Reads a number of bytes starting from a given offset.
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize>;
    /// Writes a number of bytes starting from a given offset.
    fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::InvalidInput)
    }
}

impl<T: DirectRwFsFileOps> SpecialFsFile<T> {
    /// Creates a file from given file object and specified permissions.
    pub fn new_with_perm(
        fs: Arc<SimpleFs>,
        ty: NodeType,
        obj: T,
        perm: NodePermission,
    ) -> Arc<Self> {
        let node = Arc::new(SimpleFsNode::new(fs, ty, perm));
        Arc::new(Self { node, ops: obj })
    }

    /// Creates a regular file from given file operations object and specified permissions.
    pub fn new_regular_with_perm(fs: Arc<SimpleFs>, obj: T, perm: NodePermission) -> Arc<Self> {
        Self::new_with_perm(fs, NodeType::RegularFile, obj, perm)
    }
}

#[inherit_methods(from = "self.node")]
impl<T: DirectRwFsFileOps> NodeOps for SpecialFsFile<T> {
    fn inode(&self) -> u64;

    fn metadata(&self) -> VfsResult<Metadata>;

    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()>;

    fn filesystem(&self) -> &dyn FilesystemOps;

    fn sync(&self, data_only: bool) -> VfsResult<()>;

    fn metadata_lock(&self) -> Option<&InodeLock>;

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }

    fn len(&self) -> VfsResult<u64> {
        Ok(0)
    }

    fn flags(&self) -> NodeFlags {
        self.ops.flags()
    }
}

impl<T: DirectRwFsFileOps> RegularFileOps for SpecialFsFile<T> {
    fn open(&self, access: OpenAccess) -> VfsResult<Option<FileNode>> {
        let Some(ops) = self.ops.open(access)? else {
            return Ok(None);
        };
        Ok(Some(FileNode::new(Arc::new(Self {
            node: self.node.clone(),
            ops,
        }))))
    }

    fn supports_seek_end(&self) -> bool {
        self.ops.supports_seek_end()
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        self.ops.read_at(buf, offset)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        self.ops.write_at(buf, offset)
    }

    fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
        let w = self.ops.write_at(buf, 0)?;
        Ok((w, 0))
    }

    fn set_len(&self, len: u64) -> VfsResult<()> {
        if len == 0 {
            // Shell redirection usually opens these files with O_TRUNC.
            return Ok(());
        }
        Err(VfsError::InvalidInput)
    }
}

// TODO: create a linux like seq file that supports iterating content in chunks instead of reading all content at once, to avoid large memory usage for large files.
/// A Sequential file, which only supports reading all content. It is used for procfs and sysfs.
pub struct SeqObject {
    ops: Arc<dyn SimpleFileOps>,
    content_cache: Mutex<Option<Vec<u8>>>,
}

impl DirectRwFsFileOps for SeqObject {
    fn open(&self, access: OpenAccess) -> VfsResult<Option<Self>> {
        Ok(access.contains(OpenAccess::READ).then(|| self.new_open()))
    }

    fn supports_seek_end(&self) -> bool {
        false
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        let mut cache = self.content_cache.lock();
        if cache.is_none() || offset == 0 {
            let content = self.ops.read_all()?;
            *cache = Some(content.into_owned());
        }

        let data = cache.as_ref().unwrap();
        if offset >= data.len() as u64 {
            return Ok(0);
        }
        let data = &data[offset as usize..];
        let read = data.len().min(buf.len());
        buf[..read].copy_from_slice(&data[..read]);
        Ok(read)
    }
}

impl SeqObject {
    /// Creates a new `SeqObject` instance with given file operations.
    /// Now, we just reuse `SimpleFileOps` for simplicity, but we will likely
    /// need a separate trait for `SeqObject` in the future when we want to support
    /// more features like iterating content.
    pub fn new(ops: impl SimpleFileOps) -> Self {
        Self {
            content_cache: Mutex::new_initialized(None),
            ops: Arc::new(ops),
        }
    }

    /// Creates a per-open instance sharing the same content provider but with
    /// an independent, empty cache. Two independent `open()` calls get
    /// isolated caches; duplicated file handles (`dup()`) share one.
    fn new_open(&self) -> Self {
        Self {
            ops: self.ops.clone(),
            content_cache: Mutex::new(None),
        }
    }
}
