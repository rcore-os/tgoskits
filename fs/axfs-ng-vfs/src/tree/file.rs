use alloc::{borrow::Cow, boxed::Box, string::String, sync::Arc, vec::Vec};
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

impl SimpleFileContent for Cow<'static, [u8]> {
    fn into_content(self) -> Cow<'static, [u8]> {
        self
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

/// A cached sequential-file record paired with an optional producer-owned
/// validation token.
///
/// Ordinary sequential files construct records with [`SeqRecord::plain`] and
/// incur no validation overhead. Sensitive producers (such as
/// `/proc/<pid>/syscall`) can attach an opaque validation object via
/// [`SeqRecord::with_validation`] whose lifetime matches the cached bytes.
pub struct SeqRecord {
    bytes: Cow<'static, [u8]>,
    validation: Option<Box<dyn Any + Send + Sync>>,
}

impl SeqRecord {
    /// Creates a plain record with no extra continuation validation state.
    pub fn plain(bytes: impl Into<Cow<'static, [u8]>>) -> Self {
        Self {
            bytes: bytes.into(),
            validation: None,
        }
    }

    /// Creates a record bound to a producer-owned validation token.
    ///
    /// While this record remains cached inside [`SeqObject`], `validation`
    /// stays alive with the buffered bytes and is passed back to
    /// [`SeqFileOps::validate_record`] before serving any contiguous tail read.
    pub fn with_validation<V: Any + Send + Sync + 'static>(
        bytes: impl Into<Cow<'static, [u8]>>,
        validation: V,
    ) -> Self {
        Self {
            bytes: bytes.into(),
            validation: Some(Box::new(validation)),
        }
    }

    /// Returns the buffered bytes of this record.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Consumes this record and returns its buffered bytes.
    pub fn into_bytes(self) -> Cow<'static, [u8]> {
        self.bytes
    }

    /// Returns the optional producer-owned validation token bound to this record.
    pub fn validation(&self) -> Option<&(dyn Any + Send + Sync)> {
        self.validation.as_deref()
    }
}

/// Content producer and optional record-validation hook for a single-record
/// [`SeqObject`] file.
pub trait SeqFileOps: Send + Sync + 'static {
    /// Generates a fresh sequential record snapshot.
    ///
    /// Returning [`Cow::Borrowed`] avoids copying static payloads on open or
    /// read.
    fn read_all(&self) -> VfsResult<Cow<'static, [u8]>>;

    /// Generates a fresh [`SeqRecord`], optionally attaching producer-owned
    /// validation state bound to the lifetime of the cached bytes.
    ///
    /// Ordinary sequential files inherit the default implementation and return
    /// [`SeqRecord::plain`] with no continuation validation overhead.
    fn read_record(&self) -> VfsResult<SeqRecord> {
        Ok(SeqRecord::plain(self.read_all()?))
    }

    /// Validates a previously cached record before serving bytes on a
    /// contiguous continuation read (`offset == read_pos`).
    ///
    /// Only invoked when the cached [`SeqRecord`] carries a validation token.
    /// Returning `Err(err)` discards the entire cached record and rejects
    /// non-zero continuation reads until the caller restarts from offset `0`,
    /// ensuring bytes from two different security contexts are never spliced.
    fn validate_record(&self, _validation: &(dyn Any + Send + Sync)) -> VfsResult<()> {
        Ok(())
    }
}

impl<F, R> SeqFileOps for F
where
    F: Fn() -> VfsResult<R> + Send + Sync + 'static,
    R: SimpleFileContent,
{
    fn read_all(&self) -> VfsResult<Cow<'static, [u8]>> {
        Ok((self)()?.into_content())
    }
}

struct SeqReadState {
    record: Option<SeqRecord>,
    read_pos: u64,
    /// When a validated record fails continuation validation, keep rejecting
    /// non-zero reads on this open description until the caller restarts from
    /// offset `0`, preventing a freshly generated snapshot from being spliced
    /// onto an already-consumed prefix.
    invalidated_err: Option<VfsError>,
}

// TODO: support multi-record streaming iteration for very large virtual files.
/// A single-record sequential file with per-open-description caching.
///
/// Each [`DirectRwFsFileOps::open`] creates an independent reader state backed
/// by the same [`SeqFileOps`], so `dup`/`fork` share the cached record and
/// `read_pos` while independent opens remain isolated.
///
/// Matching Linux `seq_read_iter` for single-record files, the record is
/// regenerated on the first read, when reading from offset `0`, or whenever
/// `offset != read_pos` (non-contiguous seek/`pread`). Contiguous reads reuse
/// the cached record and return `0` at EOF without regenerating. If the cached
/// record carries a validation token and [`SeqFileOps::validate_record`]
/// rejects it, the entire cached record is discarded and subsequent non-zero
/// reads fail until the caller restarts at offset `0`.
pub struct SeqObject {
    ops: Arc<dyn SeqFileOps>,
    state: Mutex<SeqReadState>,
}

impl DirectRwFsFileOps for SeqObject {
    fn open(&self, _access: OpenAccess) -> VfsResult<Option<Self>> {
        Ok(Some(Self {
            ops: Arc::clone(&self.ops),
            state: Mutex::new_initialized(SeqReadState {
                record: None,
                read_pos: 0,
                invalidated_err: None,
            }),
        }))
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut state = self.state.lock();
        if offset != 0
            && let Some(err) = state.invalidated_err
        {
            return Err(err);
        }

        let needs_refresh = state.record.is_none() || offset == 0 || offset != state.read_pos;
        if needs_refresh {
            match self.ops.read_record() {
                Ok(record) => {
                    state.record = Some(record);
                    state.invalidated_err = None;
                }
                Err(err) => {
                    if err != VfsError::Interrupted {
                        state.record = None;
                        state.read_pos = 0;
                    }
                    return Err(err);
                }
            }
        } else if let Some(validation) = state.record.as_ref().and_then(SeqRecord::validation)
            && let Err(err) = self.ops.validate_record(validation)
        {
            if err == VfsError::Interrupted {
                // Retryable interruption delivered no bytes: preserve the
                // cached record and `read_pos` so retrying at the same offset
                // re-validates and resumes the same snapshot without splicing.
                return Err(err);
            }
            state.record = None;
            state.read_pos = 0;
            state.invalidated_err = Some(err);
            return Err(err);
        }

        let data = state.record.as_ref().map_or(&[][..], SeqRecord::bytes);
        let read = usize::try_from(offset)
            .ok()
            .filter(|&start| start < data.len())
            .map_or(0, |start| {
                let slice = &data[start..];
                let count = slice.len().min(buf.len());
                buf[..count].copy_from_slice(&slice[..count]);
                count
            });
        state.read_pos = offset.saturating_add(read as u64);
        Ok(read)
    }
}

impl SeqObject {
    /// Creates a new `SeqObject` instance backed by `ops`.
    pub fn new(ops: impl SeqFileOps) -> Self {
        Self {
            ops: Arc::new(ops),
            state: Mutex::new_initialized(SeqReadState {
                record: None,
                read_pos: 0,
                invalidated_err: None,
            }),
        }
    }
}
