//! In-memory directory structure, inode metadata, and quota accounting.
//! The embedding runtime supplies the storage used by regular inodes.

#![no_std]

extern crate alloc;

use alloc::{
    borrow::ToOwned,
    boxed::Box,
    collections::BTreeMap,
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    any::Any,
    borrow::Borrow,
    cmp::Ordering,
    num::NonZeroU64,
    sync::atomic::{AtomicU64, Ordering as AtomicOrdering},
    time::Duration,
};

use ax_sync::{Mutex, RawSpinLock};
use axfs_ng_vfs::{
    CreateAttr, CreateSpec, DirEntry, DirEntrySink, DirMutOps, DirNode, DirNodeOps,
    DirectoryCursor, FileNode, FileRangeOperation, Filesystem, FilesystemMountLease, FilesystemOps,
    Metadata, MetadataUpdate, NodeFlags, NodeOps, NodePermission, NodeType, Reference,
    RegularFileOps, RenameOptions, ResidentPageQuota, StatFs, SymlinkOps, TypeMap, VfsDomain,
    VfsError, VfsResult, WeakDirEntry, XattrOps, XattrSetMode,
};
use hashbrown::HashMap;
use slab::Slab;

const TMPFS_MAGIC: u32 = 0x0102_1994;
const RAMFS_MAGIC: u32 = 0x8584_58f6;
const STATFS_BLOCK_SIZE: u64 = 4096;
const INLINE_SYMLINK_BYTES: usize = 128;

const TMPFS_NESTED_DIR_ENTRIES_SUBCLASS: u32 = 1;

#[derive(PartialEq, Eq, Hash, Clone)]
struct FileName(Arc<str>);

impl PartialOrd for FileName {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for FileName {
    fn cmp(&self, other: &Self) -> Ordering {
        fn index(s: &str) -> u8 {
            match s {
                "." => 0,
                ".." => 1,
                _ => 2,
            }
        }
        (index(self.0.as_ref()), self.0.as_ref()).cmp(&(index(other.0.as_ref()), other.0.as_ref()))
    }
}

impl<T> From<T> for FileName
where
    T: Into<String>,
{
    fn from(name: T) -> Self {
        Self(Arc::from(name.into().into_boxed_str()))
    }
}

impl Borrow<str> for FileName {
    fn borrow(&self) -> &str {
        self.0.as_ref()
    }
}

/// Bytes and range operations owned by one regular inode.
pub trait FileStorage: Send + Sync {
    fn len(&self) -> u64;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn read(&self, file: FileNode, dst: &mut [u8], offset: u64) -> VfsResult<usize>;
    fn write(&self, file: FileNode, src: &[u8], offset: u64) -> VfsResult<usize>;
    fn append(&self, file: FileNode, src: &[u8]) -> VfsResult<(usize, u64)>;
    fn resize(&self, file: FileNode, len: u64) -> VfsResult<()>;
    fn operate_range(
        &self,
        file: FileNode,
        offset: u64,
        len: u64,
        operation: FileRangeOperation,
    ) -> VfsResult<()>;
}

/// Tracks an inode's allocated pages against the mounted instance's quota.
struct MemoryPageQuota {
    fs: Weak<MemoryFs>,
    pages: AtomicU64,
}

impl ResidentPageQuota for MemoryPageQuota {
    fn reserve_page(&self) -> VfsResult<()> {
        let fs = self.fs.upgrade().ok_or(VfsError::BadState)?;
        fs.usage.lock_irqsave().blocks.reserve_one()?;
        self.pages.fetch_add(1, AtomicOrdering::Relaxed);
        Ok(())
    }

    fn release_page(&self) {
        self.pages.fetch_sub(1, AtomicOrdering::Relaxed);
        if let Some(fs) = self.fs.upgrade() {
            fs.usage.lock_irqsave().blocks.release_one();
        }
    }
}

/// Supplies file operations and optional typed inode state for the VFS.
pub type StorageFactory = fn(Arc<dyn ResidentPageQuota>, &mut TypeMap) -> Box<dyn FileStorage>;

/// The supported RAM filesystem configurations.
pub enum MemoryKind {
    Ramfs,
    Tmpfs {
        bytes: Option<u64>,
        inodes: Option<NonZeroU64>,
    },
}

#[derive(Clone, Copy)]
struct Quota {
    limit: Option<u64>,
    used: u64,
}

impl Quota {
    fn new(limit: Option<u64>) -> Self {
        Self { limit, used: 0 }
    }

    fn reserve_one(&mut self) -> VfsResult<()> {
        let used = self.used.checked_add(1).ok_or(VfsError::StorageFull)?;
        if self.limit.is_some_and(|limit| used > limit) {
            return Err(VfsError::StorageFull);
        }
        self.used = used;
        Ok(())
    }

    fn release_one(&mut self) {
        self.used -= 1;
    }

    fn set_limit(&mut self, limit: u64) -> VfsResult<()> {
        let new_limit = NonZeroU64::new(limit).map(NonZeroU64::get);
        if new_limit.is_some_and(|limit| self.limit.is_none() || limit < self.used) {
            return Err(VfsError::InvalidInput);
        }
        self.limit = new_limit;
        Ok(())
    }

    fn capacity(&self) -> (u64, u64) {
        match self.limit {
            Some(limit) => (limit, limit - self.used),
            None => (0, 0),
        }
    }
}

#[derive(Clone, Copy)]
struct MemoryUsage {
    zero_link_inodes: usize,
    blocks: Quota,
    inodes: Quota,
}

/// A simple in-memory filesystem that supports basic file operations.
pub struct MemoryFs {
    storage: StorageFactory,
    self_ref: Weak<Self>,
    name: &'static str,
    fs_type: u32,
    usage: RawSpinLock<MemoryUsage>,
    // Inodes may be released from atomic cleanup paths, so the slab and
    // metadata locks must not sleep.
    inodes: RawSpinLock<Slab<Arc<Inode>>>,
    // root_dir() is used while mounting pseudofs during early startup, before
    // Starry has reached a sleepable task context.
    root: RawSpinLock<Option<WeakDirEntry>>,
    mount_lease: RawSpinLock<Weak<MemoryMountLease>>,
}

#[derive(Debug)]
struct MemoryMountLease {
    filesystem: Arc<MemoryFs>,
}

impl core::fmt::Debug for MemoryFs {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MemoryFs")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl FilesystemMountLease for MemoryMountLease {}

impl Drop for MemoryMountLease {
    fn drop(&mut self) {
        let last_lease = self.filesystem.mount_lease.lock_irqsave().strong_count() == 0;
        if !last_lease {
            return;
        }
        let root = self
            .filesystem
            .root
            .lock_irqsave()
            .as_ref()
            .and_then(WeakDirEntry::upgrade);
        if let Some(root) = root {
            root.as_dir()
                .expect("memory root directory")
                .clear_cached_entries();
        }
    }
}

impl Drop for MemoryFs {
    fn drop(&mut self) {
        let used = self.usage.lock_irqsave().blocks.used;
        log::info!("releasing decoded {} filesystem ({used} blocks)", self.name);
    }
}

impl MemoryFs {
    /// Creates an empty filesystem and its instance handle.
    pub fn create(
        domain: &Arc<VfsDomain>,
        kind: MemoryKind,
        storage: StorageFactory,
    ) -> (Filesystem, Arc<Self>) {
        let (name, fs_type, size_limit, inode_limit) = match kind {
            MemoryKind::Ramfs => ("ramfs", RAMFS_MAGIC, None, None),
            MemoryKind::Tmpfs { bytes, inodes } => ("tmpfs", TMPFS_MAGIC, bytes, inodes),
        };
        let handle = Arc::new_cyclic(|this| Self {
            self_ref: this.clone(),
            storage,
            name,
            fs_type,
            usage: RawSpinLock::new(MemoryUsage {
                zero_link_inodes: 0,
                blocks: Quota::new(size_limit.map(|bytes| bytes.div_ceil(STATFS_BLOCK_SIZE))),
                inodes: Quota::new(inode_limit.map(NonZeroU64::get)),
            }),
            inodes: RawSpinLock::new(Slab::new()),
            root: RawSpinLock::new(None),
            mount_lease: RawSpinLock::new(Weak::new()),
        });
        let root_ino = Inode::new(
            &handle,
            None,
            CreateSpec::Directory,
            CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0),
            0,
        )
        .expect("an empty filesystem has quota for its root inode");
        let root = DirEntry::new_dir(
            |this| DirNode::new(MemoryNode::new(handle.clone(), root_ino, Some(this))),
            Reference::root(),
        );
        *handle.root.lock_irqsave() = Some(root.downgrade());
        (Filesystem::new(domain, handle.clone()), handle)
    }

    fn get(&self, ino: u64) -> Arc<Inode> {
        self.inodes.lock_irqsave()[ino as usize - 1].clone()
    }

    /// Atomically reconfigures tmpfs byte and inode limits. An omitted limit is
    /// preserved; zero removes it. Linux does not retroactively cap an unlimited
    /// resource or let either limit fall below current use.
    pub fn reconfigure_tmpfs_limits(
        entry: &DirEntry,
        bytes: Option<u64>,
        inodes: Option<u64>,
    ) -> VfsResult<()> {
        let node = entry.downcast::<MemoryNode>()?;
        if node.fs.fs_type != TMPFS_MAGIC {
            return Err(VfsError::InvalidInput);
        }
        let mut usage = node.fs.usage.lock_irqsave();
        let mut next = *usage;
        if let Some(bytes) = bytes {
            next.blocks.set_limit(bytes.div_ceil(STATFS_BLOCK_SIZE))?;
        }
        if let Some(inodes) = inodes {
            next.inodes.set_limit(inodes)?;
        }
        *usage = next;
        Ok(())
    }

    /// Creates an anonymous (unlinked) regular file inode within this tmpfs.
    ///
    /// The returned entry is not inserted into any directory, so it has no
    /// path-based lookup and is kept alive solely by the returned handle(s).
    pub fn create_anonymous_file(
        self: &Arc<Self>,
        name: &str,
        perm: NodePermission,
        uid: u32,
        gid: u32,
    ) -> VfsResult<DirEntry> {
        let inode = Inode::new(
            self,
            None,
            CreateSpec::Regular,
            CreateAttr::new(perm, uid, gid),
            0,
        )?;
        Ok(DirEntry::new_file(
            FileNode::new(MemoryNode::new(self.clone(), inode, None)),
            Reference::new(None, name.to_owned()),
        ))
    }
}

impl FilesystemOps for MemoryFs {
    fn check_remount_readonly(&self) -> VfsResult<()> {
        if self.usage.lock_irqsave().zero_link_inodes != 0 {
            Err(VfsError::ResourceBusy)
        } else {
            Ok(())
        }
    }

    fn capabilities(&self) -> axfs_ng_vfs::FilesystemCapabilities {
        use axfs_ng_vfs::FilesystemCapabilities;

        FilesystemCapabilities::SHARED_INODE_CACHE
    }

    fn validate_range_operation(&self, operation: FileRangeOperation) -> VfsResult<()> {
        if self.fs_type == TMPFS_MAGIC
            && !matches!(
                operation,
                FileRangeOperation::Allocate(_) | FileRangeOperation::PunchHole
            )
        {
            return Err(VfsError::OperationNotSupported);
        }
        Ok(())
    }

    fn mount_lease(&self) -> Option<Arc<dyn FilesystemMountLease>> {
        let mut installed = self.mount_lease.lock_irqsave();
        if let Some(lease) = installed.upgrade() {
            return Some(lease);
        }
        let lease = Arc::new(MemoryMountLease {
            filesystem: self.self_ref.upgrade().expect("live memory filesystem"),
        });
        *installed = Arc::downgrade(&lease);
        Some(lease)
    }

    fn name(&self) -> &str {
        self.name
    }

    fn root_dir(&self) -> DirEntry {
        let mut installed = self.root.lock_irqsave();
        if let Some(root) = installed.as_ref().and_then(WeakDirEntry::upgrade) {
            return root;
        }
        let owner = self.self_ref.upgrade().expect("live memory filesystem");
        let inode = self.get(1);
        let root = DirEntry::new_dir(
            |this| DirNode::new(MemoryNode::new(owner, inode, Some(this))),
            Reference::root(),
        );
        *installed = Some(root.downgrade());
        root
    }

    fn stat(&self) -> VfsResult<StatFs> {
        let usage = *self.usage.lock_irqsave();
        let (blocks, free_blocks) = usage.blocks.capacity();
        let (file_count, free_file_count) = usage.inodes.capacity();
        Ok(StatFs {
            fs_type: self.fs_type,
            block_size: STATFS_BLOCK_SIZE as u32,
            blocks,
            blocks_free: free_blocks,
            blocks_available: free_blocks,
            file_count,
            free_file_count,
            name_length: axfs_ng_vfs::path::MAX_NAME_LEN as _,
            fragment_size: 4096,
        })
    }
}

fn release_inode(fs: &MemoryFs, inode: &Arc<Inode>, nlink: u64) {
    let mut inodes = fs.inodes.lock_irqsave();
    let mut metadata = inode.metadata.lock_irqsave();
    if nlink != 0 && metadata.node_type != NodeType::Directory && metadata.nlink > 1 {
        fs.usage.lock_irqsave().inodes.release_one();
    }
    metadata.nlink -= nlink;
    if nlink != 0 && metadata.nlink == 0 {
        fs.usage.lock_irqsave().zero_link_inodes += 1;
    }
    if metadata.nlink == 0 && Arc::strong_count(inode) == 2 {
        fs.usage.lock_irqsave().zero_link_inodes -= 1;
        inodes.remove(metadata.inode as usize - 1);
    }
}

struct DirContent {
    // VFS dentry-cache operations call tmpfs directory ops while holding
    // RawSpinLock guards, so this per-directory map must not use a blocking
    // mutex.
    entries: RawSpinLock<HashMap<FileName, InodeRef>>,
    next_cookie: AtomicU64,
}

impl Default for DirContent {
    fn default() -> Self {
        Self {
            entries: RawSpinLock::new(HashMap::new()),
            next_cookie: AtomicU64::new(3),
        }
    }
}

enum NodeContent {
    File {
        storage: Box<dyn FileStorage>,
        quota: Arc<MemoryPageQuota>,
    },
    Symlink(String),
    Special,
    Dir(DirContent),
}

struct Inode {
    fs: Weak<MemoryFs>,
    ino: u64,
    metadata: RawSpinLock<Metadata>,
    content: NodeContent,
    // Page-cache and other inode state must survive dentry eviction and hard links.
    user_data: axfs_ng_vfs::RawSpinLock<TypeMap>,
    // Extended attributes belong to the inode so hard links observe the same
    // values. Syscall xattr paths are sleepable and never hold a directory
    // entries guard while acquiring this lock.
    xattrs: Mutex<BTreeMap<Vec<u8>, Vec<u8>>>,
}

impl Inode {
    pub fn new(
        fs: &Arc<MemoryFs>,
        parent: Option<u64>,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
        dir_entries_subclass: u32,
    ) -> VfsResult<Arc<Inode>> {
        fs.usage.lock_irqsave().inodes.reserve_one()?;
        let mut user_data = TypeMap::new();
        let content = match spec {
            CreateSpec::Directory => NodeContent::Dir(DirContent::default()),
            CreateSpec::Regular => {
                let quota = Arc::new(MemoryPageQuota {
                    fs: Arc::downgrade(fs),
                    pages: AtomicU64::new(0),
                });
                NodeContent::File {
                    storage: (fs.storage)(quota.clone(), &mut user_data),
                    quota,
                }
            }
            CreateSpec::Symlink { target } => {
                if target.len() >= STATFS_BLOCK_SIZE as usize {
                    fs.usage.lock_irqsave().inodes.release_one();
                    return Err(VfsError::NameTooLong);
                }
                // Short shmem symlinks store their NUL-terminated target inline.
                if target.len() >= INLINE_SYMLINK_BYTES {
                    let mut usage = fs.usage.lock_irqsave();
                    if let Err(error) = usage.blocks.reserve_one() {
                        usage.inodes.release_one();
                        return Err(error);
                    }
                }
                NodeContent::Symlink(target.to_owned())
            }
            _ => NodeContent::Special,
        };
        let mut inodes = fs.inodes.lock_irqsave();
        let entry = inodes.vacant_entry();
        let ino = entry.key() as u64 + 1;
        let node_type = spec.node_type();
        let metadata = Metadata {
            device: 0,
            inode: ino,
            nlink: 0,
            mode: attr.permission,
            node_type,
            uid: attr.uid,
            gid: attr.gid,
            size: 0,
            // Linux's tmpfs reports PAGE_SIZE so userspace sees a nonzero
            // st_blksize; several libcs rely on this being > 0.
            block_size: 4096,
            blocks: 0,
            rdev: spec.device().unwrap_or_default(),
            atime: Duration::default(),
            mtime: Duration::default(),
            ctime: Duration::default(),
        };
        let result = Arc::new(Self {
            fs: Arc::downgrade(fs),
            ino,
            metadata: RawSpinLock::new(metadata),
            content,
            user_data: axfs_ng_vfs::RawSpinLock::new(user_data),
            xattrs: Mutex::new(BTreeMap::new()),
        });
        fs.usage.lock_irqsave().zero_link_inodes += 1;
        entry.insert(result.clone());
        drop(inodes);
        if let NodeContent::Dir(dir) = &result.content {
            let mut entries = dir.entries.lock_irqsave_nested(dir_entries_subclass);
            entries.insert(
                ".".into(),
                InodeRef::new(fs.clone(), ino, NodeType::Directory, 1),
            );
            entries.insert(
                "..".into(),
                InodeRef::new(fs.clone(), parent.unwrap_or(ino), NodeType::Directory, 2),
            );
        }
        Ok(result)
    }

    fn storage(&self) -> VfsResult<&dyn FileStorage> {
        match &self.content {
            NodeContent::File { storage, .. } => Ok(storage.as_ref()),
            _ => Err(VfsError::InvalidInput),
        }
    }

    fn as_dir(&self) -> VfsResult<&DirContent> {
        match self.content {
            NodeContent::Dir(ref content) => Ok(content),
            _ => Err(VfsError::NotADirectory),
        }
    }
}

impl Drop for Inode {
    fn drop(&mut self) {
        let Some(fs) = self.fs.upgrade() else {
            return;
        };
        let mut usage = fs.usage.lock_irqsave();
        usage.inodes.release_one();
        if let NodeContent::Symlink(target) = &self.content
            && target.len() >= INLINE_SYMLINK_BYTES
        {
            usage.blocks.release_one();
        }
    }
}

fn xattr_not_found() -> VfsError {
    VfsError::DataMissing
}

impl XattrOps for Inode {
    fn get_xattr(&self, name: &[u8]) -> VfsResult<Vec<u8>> {
        self.xattrs
            .lock()
            .get(name)
            .cloned()
            .ok_or_else(xattr_not_found)
    }

    fn list_xattrs(&self) -> VfsResult<Vec<Vec<u8>>> {
        Ok(self.xattrs.lock().keys().cloned().collect())
    }

    fn set_xattr(&self, name: &[u8], value: &[u8], mode: XattrSetMode) -> VfsResult<()> {
        if name.is_empty() {
            return Err(VfsError::InvalidInput);
        }

        let mut xattrs = self.xattrs.lock();
        let exists = xattrs.contains_key(name);
        match mode {
            XattrSetMode::Create if exists => return Err(VfsError::AlreadyExists),
            XattrSetMode::Replace if !exists => return Err(xattr_not_found()),
            XattrSetMode::Upsert | XattrSetMode::Create | XattrSetMode::Replace => {}
        }
        xattrs.insert(name.to_vec(), value.to_vec());
        Ok(())
    }

    fn remove_xattr(&self, name: &[u8]) -> VfsResult<()> {
        self.xattrs
            .lock()
            .remove(name)
            .map(|_| ())
            .ok_or_else(xattr_not_found)
    }
}

struct InodeRef {
    fs: Arc<MemoryFs>,
    ino: u64,
    node_type: NodeType,
    cookie: u64,
}

impl InodeRef {
    pub fn new(fs: Arc<MemoryFs>, ino: u64, node_type: NodeType, cookie: u64) -> Self {
        let inode = fs.get(ino);
        let mut metadata = inode.metadata.lock_irqsave();
        if metadata.nlink == 0 {
            fs.usage.lock_irqsave().zero_link_inodes -= 1;
        }
        metadata.nlink += 1;
        drop(metadata);
        Self {
            fs,
            ino,
            node_type,
            cookie,
        }
    }

    fn new_hard_link(fs: Arc<MemoryFs>, inode: &Inode, cookie: u64) -> VfsResult<Self> {
        let mut metadata = inode.metadata.lock_irqsave();
        if metadata.node_type == NodeType::Directory {
            return Err(VfsError::OperationNotPermitted);
        }
        if metadata.nlink == 0 {
            return Err(VfsError::NotFound);
        }
        fs.usage.lock_irqsave().inodes.reserve_one()?;
        metadata.nlink += 1;
        Ok(Self {
            fs,
            ino: inode.ino,
            node_type: metadata.node_type,
            cookie,
        })
    }

    fn get(&self) -> Arc<Inode> {
        self.fs.get(self.ino)
    }

    fn metadata_for_readdir(&self) -> (u64, NodeType) {
        (self.ino, self.node_type)
    }
}

impl Drop for InodeRef {
    fn drop(&mut self) {
        release_inode(&self.fs, &self.get(), 1);
    }
}

struct MemoryNode {
    self_ref: Weak<Self>,
    fs: Arc<MemoryFs>,
    inode: Arc<Inode>,
    this: Option<WeakDirEntry>,
}

impl MemoryNode {
    pub fn new(fs: Arc<MemoryFs>, inode: Arc<Inode>, this: Option<WeakDirEntry>) -> Arc<Self> {
        Arc::new_cyclic(|self_ref| Self {
            self_ref: self_ref.clone(),
            fs,
            inode,
            this,
        })
    }

    fn file_node(&self) -> VfsResult<FileNode> {
        let node = self.self_ref.upgrade().ok_or(VfsError::BadState)?;
        Ok(FileNode::new(node))
    }

    fn new_entry(&self, name: &str, node_type: NodeType, inode: Arc<Inode>) -> VfsResult<DirEntry> {
        let fs = self.fs.clone();
        let reference = Reference::new(
            self.this.as_ref().and_then(WeakDirEntry::upgrade),
            name.to_owned(),
        );
        Ok(if node_type == NodeType::Directory {
            DirEntry::new_dir(
                |this| DirNode::new(MemoryNode::new(fs, inode, Some(this))),
                reference,
            )
        } else {
            let node = MemoryNode::new(fs, inode, None);
            match node_type {
                NodeType::Symlink => DirEntry::new_symlink(node, reference),
                NodeType::RegularFile => DirEntry::new_file(FileNode::new(node), reference),
                special => DirEntry::new_special(node, special.try_into()?, reference),
            }
        })
    }

    fn create_symlink(&self, name: &str, target: &str, attr: CreateAttr) -> VfsResult<DirEntry> {
        let dir = self.inode.as_dir()?;
        {
            let entries = dir.entries.lock_irqsave();
            if entries.contains_key(name) {
                return Err(VfsError::AlreadyExists);
            }
        }
        let inode = Inode::new(
            &self.fs,
            Some(self.inode.ino),
            CreateSpec::Symlink { target },
            attr,
            TMPFS_NESTED_DIR_ENTRIES_SUBCLASS,
        )?;
        let entry = DirEntry::new_symlink(
            MemoryNode::new(self.fs.clone(), inode.clone(), None),
            Reference::new(
                self.this.as_ref().and_then(WeakDirEntry::upgrade),
                name.to_owned(),
            ),
        );
        let mut entries = dir.entries.lock_irqsave();
        if entries.contains_key(name) {
            drop(entries);
            drop(entry);
            release_inode(&self.fs, &inode, 0);
            return Err(VfsError::AlreadyExists);
        }
        let cookie = dir.next_cookie.fetch_add(1, AtomicOrdering::Relaxed);
        entries.insert(
            name.into(),
            InodeRef::new(self.fs.clone(), inode.ino, NodeType::Symlink, cookie),
        );
        Ok(entry)
    }

    fn clear_dir_entries(inode: &Inode) {
        // Do this from unlink/rename paths while still in normal syscall
        // context. MemoryNode::drop may run during task cleanup, where a
        // blocking directory-entry mutex would panic in might_sleep().
        if let NodeContent::Dir(dir) = &inode.content {
            dir.entries.lock_irqsave().clear();
        }
    }
}

impl NodeOps for MemoryNode {
    fn inode_user_data(&self) -> Option<&axfs_ng_vfs::RawSpinLock<TypeMap>> {
        Some(&self.inode.user_data)
    }

    fn inode(&self) -> u64 {
        self.inode.ino
    }

    fn metadata(&self) -> VfsResult<Metadata> {
        let mut metadata = self.inode.metadata.lock_irqsave().clone();
        match &self.inode.content {
            NodeContent::Dir(dir) => metadata.size = dir.entries.lock_irqsave().len() as u64,
            NodeContent::File { storage, quota } => {
                metadata.size = storage.len();
                metadata.blocks =
                    quota.pages.load(AtomicOrdering::Relaxed) * (STATFS_BLOCK_SIZE / 512);
            }
            NodeContent::Symlink(target) => metadata.size = target.len() as u64,
            NodeContent::Special => {}
        }
        Ok(metadata)
    }

    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()> {
        let mut metadata = self.inode.metadata.lock_irqsave();
        if let Some(mode) = update.mode {
            metadata.mode = mode;
        }
        if let Some((uid, gid)) = update.owner {
            metadata.uid = uid;
            metadata.gid = gid;
        }
        if let Some(atime) = update.atime {
            metadata.atime = atime;
        }
        if let Some(mtime) = update.mtime {
            metadata.mtime = mtime;
        }
        Ok(())
    }

    fn filesystem(&self) -> &dyn FilesystemOps {
        self.fs.as_ref()
    }

    fn sync(&self, _data_only: bool) -> VfsResult<()> {
        Ok(())
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::ALWAYS_CACHE
    }

    fn xattr_ops(&self) -> Option<&dyn XattrOps> {
        Some(self.inode.as_ref())
    }
}

impl SymlinkOps for MemoryNode {
    fn read_link(&self) -> VfsResult<String> {
        match &self.inode.content {
            NodeContent::Symlink(target) => Ok(target.clone()),
            _ => Err(VfsError::InvalidInput),
        }
    }
}

impl RegularFileOps for MemoryNode {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        self.inode.storage()?.read(self.file_node()?, buf, offset)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        self.inode.storage()?.write(self.file_node()?, buf, offset)
    }

    fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
        self.inode.storage()?.append(self.file_node()?, buf)
    }

    fn set_len(&self, len: u64) -> VfsResult<()> {
        self.inode.storage()?.resize(self.file_node()?, len)
    }

    fn operate_range(&self, offset: u64, len: u64, operation: FileRangeOperation) -> VfsResult<()> {
        self.inode
            .storage()?
            .operate_range(self.file_node()?, offset, len, operation)
    }
}
impl DirNodeOps for MemoryNode {
    fn read_dir(&self, cursor: DirectoryCursor, sink: &mut dyn DirEntrySink) -> VfsResult<usize> {
        let offset = cursor.offset();
        let dir = self.inode.as_dir()?;
        let entries = loop {
            let entries = dir.entries.lock_irqsave();
            let count = entries
                .values()
                .filter(|entry| offset == 0 || entry.cookie >= offset)
                .count();
            drop(entries);

            let mut snapshot = Vec::new();
            snapshot
                .try_reserve(count)
                .map_err(|_| VfsError::NoMemory)?;

            let entries = dir.entries.lock_irqsave();
            let live_count = entries
                .values()
                .filter(|entry| offset == 0 || entry.cookie >= offset)
                .count();
            if live_count > snapshot.capacity() {
                continue;
            }
            for (name, entry) in entries.iter() {
                if offset != 0 && entry.cookie < offset {
                    continue;
                }
                let (ino, node_type) = entry.metadata_for_readdir();
                snapshot.push((entry.cookie, name.0.clone(), ino, node_type));
            }
            snapshot.sort_by_key(|(cookie, ..)| *cookie);
            break snapshot;
        };

        let mut count = 0;
        for (cookie, name, ino, node_type) in entries {
            if !sink.accept(
                name.as_bytes(),
                ino,
                node_type,
                DirectoryCursor::new(cookie + 1),
            ) {
                return Ok(count);
            }
            count += 1;
        }
        Ok(count)
    }

    fn lookup(&self, name: axfs_ng_vfs::path::ValidatedName<'_>) -> VfsResult<DirEntry> {
        let name = name.as_str();
        let dir = self.inode.as_dir()?;
        let entries = dir.entries.lock_irqsave();

        let entry = entries.get(name).ok_or(VfsError::NotFound)?;
        let inode = entry.get();
        let node_type = inode.metadata.lock_irqsave().node_type;
        self.new_entry(name, node_type, inode)
    }

    // TODO: atomicity

    fn mut_ops(&self) -> VfsResult<&dyn DirMutOps> {
        Ok(self)
    }
}

impl DirMutOps for MemoryNode {
    fn create(
        &self,
        name: axfs_ng_vfs::path::ValidatedName<'_>,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> VfsResult<DirEntry> {
        let name = name.as_str();
        if let CreateSpec::Symlink { target } = spec {
            return self.create_symlink(name, target, attr);
        }
        let node_type = spec.node_type();
        let dir = self.inode.as_dir()?;
        let mut entries = dir.entries.lock_irqsave();

        if entries.contains_key(name) {
            return Err(VfsError::AlreadyExists);
        }
        let inode = Inode::new(
            &self.fs,
            Some(self.inode.ino),
            spec,
            attr,
            TMPFS_NESTED_DIR_ENTRIES_SUBCLASS,
        )?;
        let cookie = dir.next_cookie.fetch_add(1, AtomicOrdering::Relaxed);
        entries.insert(
            name.into(),
            InodeRef::new(self.fs.clone(), inode.ino, node_type, cookie),
        );
        self.new_entry(name, node_type, inode)
    }

    fn link(&self, name: &str, target: &DirEntry) -> VfsResult<DirEntry> {
        let dir = self.inode.as_dir()?;
        let mut entries = dir.entries.lock_irqsave();

        let target = target.downcast::<Self>()?;
        if !Arc::ptr_eq(&self.fs, &target.fs) {
            return Err(VfsError::CrossesDevices);
        }

        if entries.contains_key(name) {
            return Err(VfsError::AlreadyExists);
        }
        let inode = target.inode.clone();
        let node_type = inode.metadata.lock_irqsave().node_type;
        let cookie = dir.next_cookie.fetch_add(1, AtomicOrdering::Relaxed);
        let link = InodeRef::new_hard_link(self.fs.clone(), &inode, cookie)?;
        entries.insert(name.into(), link);
        self.new_entry(name, node_type, inode)
    }

    fn unlink(&self, name: &str, is_dir: bool) -> VfsResult<()> {
        let dir = self.inode.as_dir()?;

        let (entry, inode) = {
            let mut entries = dir.entries.lock_irqsave();
            let Some(entry) = entries.get(name) else {
                return Err(VfsError::NotFound);
            };
            let inode = entry.get();
            match (&inode.content, is_dir) {
                (NodeContent::Dir(_), false) => return Err(VfsError::IsADirectory),
                (NodeContent::Dir(contents), true) => {
                    let children = contents
                        .entries
                        .lock_irqsave_nested(TMPFS_NESTED_DIR_ENTRIES_SUBCLASS);
                    if children.len() > 2 {
                        return Err(VfsError::DirectoryNotEmpty);
                    }
                }
                (_, true) => return Err(VfsError::NotADirectory),
                _ => {}
            }
            let entry = entries.remove(name).ok_or(VfsError::NotFound)?;
            (entry, inode)
        };

        Self::clear_dir_entries(&inode);
        drop(entry);

        Ok(())
    }

    fn rename(
        &self,
        src_name: &str,
        dst_dir: &DirNode,
        dst_name: &str,
        options: RenameOptions,
    ) -> VfsResult<()> {
        if options.exchange() || options.whiteout() {
            return Err(VfsError::OperationNotSupported);
        }
        let dst_node = dst_dir.downcast::<Self>()?;
        if let Ok(entry) = dst_dir.lookup(dst_name) {
            let src_entry = self.lookup(axfs_ng_vfs::path::ValidatedName::parse(src_name)?)?;
            if options.no_replace() {
                return Err(VfsError::AlreadyExists);
            }
            if entry.inode() == src_entry.inode() {
                return Ok(());
            }
        }

        let mut src_entry = {
            let mut entries = self.inode.as_dir()?.entries.lock_irqsave();
            entries.remove(src_name).ok_or(VfsError::NotFound)?
        };
        let dst_dir = dst_node.inode.as_dir()?;
        src_entry.cookie = dst_dir.next_cookie.fetch_add(1, AtomicOrdering::Relaxed);
        let overwritten = {
            let mut entries = dst_dir.entries.lock_irqsave();
            entries.insert(dst_name.into(), src_entry)
        };
        if let Some(entry) = overwritten {
            Self::clear_dir_entries(&entry.get());
            drop(entry);
        }
        Ok(())
    }
}

impl Drop for MemoryNode {
    fn drop(&mut self) {
        release_inode(&self.fs, &self.inode, 0);
    }
}
