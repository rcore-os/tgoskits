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
    /// Delegates to [`SimpleFsNode::set_fixed_size`].
    pub fn set_fixed_size(&self, size: u64) {
        self.node.set_fixed_size(size);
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

    /// Reports a fixed `st_size` from `metadata()` and `len()` for special
    /// pseudo files that mirror a fixed-length binary object (such as sysfs
    /// binary attributes).
    ///
    /// Delegates to [`SimpleFsNode::set_fixed_size`].
    pub fn set_fixed_size(&self, size: u64) {
        self.node.set_fixed_size(size);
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
        Ok(self.node.metadata.lock_irqsave().size)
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

/// Policy returned by [`SeqFileOps::classify_error`] when record generation or
/// continuation validation fails while a sequential reader already holds state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeqErrorAction {
    /// Preserve any previously cached record and logical cursor so the caller
    /// can retry cleanly (re-running validation on the next contiguous read).
    Retry,
    /// Discard any previously cached record and reject subsequent non-zero
    /// reads on this open description with the failing error until the caller
    /// restarts at offset `0` and succeeds.
    Invalidate,
}

/// A cached sequential-file record paired with a producer-defined validation
/// value whose lifetime matches the buffered bytes.
///
/// Ordinary sequential files use `V = ()` via [`SeqRecord::plain`]. Sensitive
/// producers (such as `/proc/<pid>/syscall`) attach a strongly typed validation
/// snapshot via [`SeqRecord::with_validation`] with no type erasure or
/// downcasting.
pub struct SeqRecord<V = ()> {
    bytes: Cow<'static, [u8]>,
    validation: V,
}

impl SeqRecord<()> {
    /// Creates a plain record with no extra continuation validation state.
    pub fn plain(bytes: impl Into<Cow<'static, [u8]>>) -> Self {
        Self {
            bytes: bytes.into(),
            validation: (),
        }
    }
}

impl<V> SeqRecord<V> {
    /// Creates a record bound to a producer-owned validation value.
    ///
    /// While this record remains cached inside [`SeqObject`], `validation`
    /// stays alive alongside the buffered bytes and is passed back to
    /// [`SeqFileOps::validate_record`] before serving any contiguous tail read.
    pub fn with_validation(bytes: impl Into<Cow<'static, [u8]>>, validation: V) -> Self {
        Self {
            bytes: bytes.into(),
            validation,
        }
    }

    /// Returns the buffered bytes of this record.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns the producer-owned validation value bound to this record.
    pub fn validation(&self) -> &V {
        &self.validation
    }
}

/// Content producer and continuation-validation contract for a single-record
/// [`SeqObject`] file.
///
/// # Concurrency & Lifetime
///
/// [`SeqObject`] serializes all reads on one open file description behind its
/// internal per-open mutex, so [`read_record`](Self::read_record) and
/// [`validate_record`](Self::validate_record) are called while that mutex is
/// held. Producers must not re-enter the same [`SeqObject`]. Independent opens
/// hold distinct mutexes and never block one another.
pub trait SeqFileOps: Send + Sync + 'static {
    /// Producer-owned validation state retained alongside a cached record.
    type Validation: Send + Sync + 'static;

    /// Generates a fresh sequential record snapshot.
    ///
    /// Returning [`Cow::Borrowed`] avoids copying static payloads on open or
    /// read.
    fn read_record(&self) -> VfsResult<SeqRecord<Self::Validation>>;

    /// Validates a previously cached record before serving a contiguous
    /// continuation read (`offset == next`, including EOF).
    ///
    /// Ordinary producers keep the default `Ok(())`.
    fn validate_record(&self, _validation: &Self::Validation) -> VfsResult<()> {
        Ok(())
    }

    /// Classifies an error returned by [`read_record`](Self::read_record) or
    /// [`validate_record`](Self::validate_record).
    ///
    /// [`VfsError::Interrupted`] is always treated as retryable by
    /// [`SeqObject`]. Ordinary sequential files inherit [`SeqErrorAction::Retry`]
    /// so transient errors never lock out non-zero reads. Protected producers
    /// return [`SeqErrorAction::Invalidate`] for authorization denials,
    /// disappeared targets, or security-context mismatches so an open
    /// description cannot splice a fresh record onto a previously consumed
    /// prefix, while keeping bounded sampling retries as
    /// [`SeqErrorAction::Retry`].
    fn classify_error(&self, _err: VfsError) -> SeqErrorAction {
        SeqErrorAction::Retry
    }
}

/// Adapts any [`SimpleFileOps`] implementation for use with [`SeqObject`].
///
/// Because [`SimpleFileOps::read_all`] borrows `&self` for the duration of the
/// call, borrowed slices are copied into an owned buffer so the cached
/// [`SeqRecord`] can outlive the call; already-owned buffers move without
/// copying. Closures returning `'static` payloads can implement [`SeqFileOps`]
/// directly via [`SeqObject::from_ops`] to preserve zero-copy borrows.
pub struct PlainSeq<T>(T);

impl<T> PlainSeq<T> {
    /// Wraps a [`SimpleFileOps`] value as a plain [`SeqFileOps`] producer.
    pub fn new(ops: T) -> Self {
        Self(ops)
    }
}

impl<T: SimpleFileOps> SeqFileOps for PlainSeq<T> {
    type Validation = ();

    fn read_record(&self) -> VfsResult<SeqRecord<()>> {
        Ok(SeqRecord::plain(self.0.read_all()?.into_owned()))
    }
}

impl<F, R> SeqFileOps for F
where
    F: Fn() -> VfsResult<R> + Send + Sync + 'static,
    R: SimpleFileContent,
{
    type Validation = ();

    fn read_record(&self) -> VfsResult<SeqRecord<()>> {
        Ok(SeqRecord::plain((self)()?.into_content()))
    }
}

// TODO: support multi-record streaming iteration for very large virtual files.
/// A single-record sequential file with per-open-description caching.
///
/// # Open-Description Isolation & Locking
///
/// Each [`DirectRwFsFileOps::open`] creates an independent reader state backed
/// by the same `Arc<S>`, so `dup`/`fork` share one cached record, logical
/// cursor, and mutex while independent opens stay completely isolated.
///
/// # Refresh, Continuation, Retryable Errors & Invalidation Recovery
///
/// - Zero-length reads (`buf.is_empty()`) return `Ok(0)` immediately without
///   generating a record or mutating state.
/// - On the first read (`Empty`), at offset `0`, or on a discontinuous
///   non-zero offset (`offset != next`), a fresh candidate record is generated
///   first and replaces the cached record only on `Ok`. A first non-zero
///   `pread` is allowed.
/// - Contiguous non-zero reads (`offset == next`, including EOF) invoke
///   [`SeqFileOps::validate_record`] on the cached record without resampling;
///   bytes are copied and `next` advances only on `Ok`.
/// - [`VfsError::Interrupted`] and errors classified as
///   [`SeqErrorAction::Retry`] preserve the existing state (`Empty`, `Ready`,
///   or `Invalidated`) unchanged and return `Err` with zero bytes delivered.
/// - Errors classified as [`SeqErrorAction::Invalidate`] while a `Ready`
///   record is cached discard that record and transition the open description
///   to `Invalidated(err)` with zero bytes delivered. While `Invalidated`,
///   non-zero reads return the recorded error without regenerating; only a
///   successful read from offset `0` clears the invalidation.
pub struct SeqObject<S: SeqFileOps> {
    ops: Arc<S>,
    state: Mutex<SeqReadState<S::Validation>>,
}

impl<T: SimpleFileOps> SeqObject<PlainSeq<T>> {
    /// Creates a new sequential file backed by any [`SimpleFileOps`]
    /// implementation (including ordinary closures).
    pub fn new(ops: T) -> Self {
        Self::from_ops(PlainSeq::new(ops))
    }
}

impl<S: SeqFileOps> SeqObject<S> {
    /// Creates a new sequential file backed directly by a [`SeqFileOps`]
    /// producer (for typed validation or zero-copy `'static` closures).
    pub fn from_ops(ops: S) -> Self {
        Self::from_arc(Arc::new(ops))
    }

    fn from_arc(ops: Arc<S>) -> Self {
        Self {
            ops,
            state: Mutex::new_initialized(SeqReadState::Empty),
        }
    }
}

impl<S: SeqFileOps> DirectRwFsFileOps for SeqObject<S> {
    fn open(&self, _access: OpenAccess) -> VfsResult<Option<Self>> {
        Ok(Some(Self::from_arc(Arc::clone(&self.ops))))
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut state = self.state.lock();
        state.ensure_ready(self.ops.as_ref(), offset)?;
        Ok(state.copy_and_advance(buf, offset))
    }
}

enum SeqReadState<V> {
    Empty,
    Ready { record: SeqRecord<V>, next: u64 },
    Invalidated(VfsError),
}

impl<V> SeqReadState<V> {
    fn ensure_ready<S>(&mut self, ops: &S, offset: u64) -> VfsResult<()>
    where
        S: SeqFileOps<Validation = V>,
    {
        match self {
            Self::Invalidated(saved_err) if offset != 0 => Err(*saved_err),
            Self::Empty => {
                let record = ops.read_record()?;
                *self = Self::Ready { record, next: 0 };
                Ok(())
            }
            Self::Invalidated(_) => self.refresh_protected(ops),
            Self::Ready { next, .. } if offset == 0 || offset != *next => {
                self.refresh_protected(ops)
            }
            Self::Ready { record, .. } => match ops.validate_record(record.validation()) {
                Ok(()) => Ok(()),
                Err(err) => self.fail_protected(ops, err),
            },
        }
    }

    fn refresh_protected<S>(&mut self, ops: &S) -> VfsResult<()>
    where
        S: SeqFileOps<Validation = V>,
    {
        match ops.read_record() {
            Ok(record) => {
                *self = Self::Ready { record, next: 0 };
                Ok(())
            }
            Err(err) => self.fail_protected(ops, err),
        }
    }

    fn fail_protected<S>(&mut self, ops: &S, err: VfsError) -> VfsResult<()>
    where
        S: SeqFileOps<Validation = V>,
    {
        if err != VfsError::Interrupted && ops.classify_error(err) == SeqErrorAction::Invalidate {
            *self = Self::Invalidated(err);
        }
        Err(err)
    }

    fn copy_and_advance(&mut self, buf: &mut [u8], offset: u64) -> usize {
        let Self::Ready { record, next } = self else {
            unreachable!("ensure_ready only returns Ok in SeqReadState::Ready");
        };
        let data = record.bytes();
        let read = usize::try_from(offset)
            .ok()
            .filter(|&start| start < data.len())
            .map_or(0, |start| {
                let slice = &data[start..];
                let count = slice.len().min(buf.len());
                buf[..count].copy_from_slice(&slice[..count]);
                count
            });
        *next = offset.saturating_add(read as u64);
        read
    }
}
