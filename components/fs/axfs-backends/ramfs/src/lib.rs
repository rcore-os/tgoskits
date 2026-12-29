//! In-memory directory structure, inode metadata, and quota accounting.
//! The embedding runtime supplies regular-file storage and the realtime clock.

#![no_std]

extern crate alloc;

mod registration;
mod transaction;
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
    CreateAttr, CreateSpec, DirEntry, DirEntrySink, DirNode, DirNodeOps, DirectoryCursor, FileNode,
    FileRangeOperation, FileTime, Filesystem, FilesystemId, FilesystemMountLease, FilesystemOps,
    InodeId, InodeIdentityReservation, InodeIdentityToken, InodeLock, Metadata, MetadataUpdate,
    NodeFlags, NodeOps, NodePermission, NodeType, Reference, RegularFileOps, StatFs, SymlinkOps,
    TypeMap, VfsDomain, VfsError, VfsResult, WeakDirEntry, XattrOps, XattrSetMode,
};
use hashbrown::HashMap;
use slab::Slab;
use transaction::retire_directory;

const TMPFS_MAGIC: u32 = 0x0102_1994;
const RAMFS_MAGIC: u32 = 0x8584_58f6;
const STATFS_BLOCK_SIZE: u64 = 4096;
const STAT_BLOCK_SIZE: u64 = 512;
const DEFAULT_TMPFS_SIZE: u64 = 4 * 1024 * 1024 * 1024;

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
pub trait FileStorage: Any + Send + Sync {
    /// Returns the current byte length of the file.
    fn len(&self) -> u64;
    /// Returns the number of bytes occupied by resident storage pages.
    fn allocated_bytes(&self) -> u64;
    /// Returns whether the current byte length is zero.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Reads up to `dst.len()` bytes starting at byte `offset`.
    ///
    /// Returns the number of bytes read. `file` identifies the open inode
    /// context used by the storage implementation.
    fn read(&self, file: FileNode, dst: &mut [u8], offset: u64) -> VfsResult<usize>;
    /// Writes up to `src.len()` bytes starting at byte `offset`.
    ///
    /// Returns the number of bytes written. Extending the file must update the
    /// associated quota and may fail with [`VfsError::StorageFull`].
    fn write(&self, file: FileNode, src: &[u8], offset: u64) -> VfsResult<usize>;
    /// Appends `src` at the current end of file.
    ///
    /// Returns the number of bytes written and the resulting file length.
    fn append(&self, file: FileNode, src: &[u8]) -> VfsResult<(usize, u64)>;
    /// Truncates or extends the file to `len` bytes.
    ///
    /// The storage implementation must keep quota usage synchronized and may
    /// fail with [`VfsError::StorageFull`] when growth exceeds the limit.
    fn resize(&self, file: FileNode, len: u64) -> VfsResult<()>;
    /// Applies a storage or mapping operation to the byte range at `offset`.
    fn operate_range(
        &self,
        file: FileNode,
        offset: u64,
        len: u64,
        operation: FileRangeOperation,
    ) -> VfsResult<()>;
}

/// Quota of the mounted instance. Storage commits it with its length changes.
pub struct QuotaCharge(Weak<MemoryFs>);

impl QuotaCharge {
    /// Changes this inode's charged byte usage from `old_len` to `new_len`.
    ///
    /// Returns [`VfsError::StorageFull`] when growth would exceed the mounted
    /// filesystem's byte limit, or [`VfsError::BadState`] after the filesystem
    /// instance has been released.
    pub fn resize(&self, old_len: u64, new_len: u64) -> VfsResult<()> {
        self.0
            .upgrade()
            .ok_or(VfsError::BadState)?
            .resize_usage(old_len, new_len)
    }
}

/// Supplies file operations and optional typed inode state for the VFS.
pub type StorageFactory = fn(QuotaCharge, &mut TypeMap) -> Box<dyn FileStorage>;

/// The supported RAM filesystem configurations.
pub enum MemoryKind {
    /// An in-memory filesystem with no byte or inode limits.
    Ramfs,
    /// A writable device namespace populated by the embedding runtime.
    Devtmpfs,
    /// A tmpfs instance with optional byte and inode limits.
    Tmpfs {
        /// Maximum total stored bytes; `None` disables the hard byte limit.
        bytes: Option<u64>,
        /// Maximum number of inodes; `None` disables the inode limit.
        inodes: Option<NonZeroU64>,
    },
}

/// A simple in-memory filesystem that supports basic file operations.
pub struct MemoryFs {
    domain: Arc<VfsDomain>,
    id: FilesystemId,
    storage: StorageFactory,
    wall_time: Option<fn() -> Duration>,
    self_ref: Weak<Self>,
    name: &'static str,
    fs_type: u32,
    size_limit: Option<u64>,
    used_bytes: AtomicU64,
    inode_limit: Option<NonZeroU64>,
    used_inodes: AtomicU64,
    // Inodes may be released from atomic cleanup paths, so the slab and
    // metadata locks must not sleep. Retired slots stay reserved while
    // domain lifecycle observers run outside locks or identity tokens remain.
    inodes: RawSpinLock<Slab<InodeSlot>>,
    // root_dir() is used while mounting pseudofs during early startup, before
    // Starry has reached a sleepable task context.
    root: RawSpinLock<Option<WeakDirEntry>>,
    mount_lease: RawSpinLock<Weak<MemoryMountLease>>,
    #[cfg(feature = "host-test")]
    after_release_unlock_hook: RawSpinLock<Option<ReleaseUnlockHook>>,
}

#[cfg(feature = "host-test")]
type ReleaseUnlockHook = Arc<dyn Fn(u64) + Send + Sync>;

#[derive(Debug)]
struct MemoryMountLease {
    _filesystem: Arc<MemoryFs>,
}

struct InodeSlot {
    inode: Option<Arc<Inode>>,
    reservations: usize,
    notifying: bool,
}

/// Owned non-slab reference to a live [`Inode`].
///
/// Every non-slab reference in `axfs-ramfs` must be held through `InodeHandle`
/// so its final decrement runs inside [`MemoryFs::inodes`] before checking
/// whether only the slab reference remains.
struct InodeHandle {
    fs: Arc<MemoryFs>,
    inode: Option<Arc<Inode>>,
}

impl InodeHandle {
    fn from_raw(fs: Arc<MemoryFs>, inode: Arc<Inode>) -> Self {
        Self {
            fs,
            inode: Some(inode),
        }
    }

    fn as_arc(&self) -> &Arc<Inode> {
        self.inode.as_ref().expect("live inode handle")
    }

    fn ptr_eq_arc(&self, other: &Arc<Inode>) -> bool {
        Arc::ptr_eq(self.as_arc(), other)
    }
}

impl Clone for InodeHandle {
    fn clone(&self) -> Self {
        Self {
            fs: self.fs.clone(),
            inode: Some(self.as_arc().clone()),
        }
    }
}

impl core::ops::Deref for InodeHandle {
    type Target = Inode;

    fn deref(&self) -> &Self::Target {
        self.as_arc()
    }
}

impl Drop for InodeHandle {
    fn drop(&mut self) {
        if let Some(inode) = self.inode.take() {
            let ino = inode.ino;
            release_inode(&self.fs, Some(inode), ino, 0);
        }
    }
}

struct RamInodeReservation {
    fs: Weak<MemoryFs>,
    slot: usize,
}

impl InodeIdentityReservation for RamInodeReservation {}

impl Drop for RamInodeReservation {
    fn drop(&mut self) {
        let Some(fs) = self.fs.upgrade() else {
            return;
        };
        let mut inodes = fs.inodes.lock_irqsave();
        if let Some(slot) = inodes.get_mut(self.slot) {
            slot.reservations = slot
                .reservations
                .checked_sub(1)
                .expect("memory inode reservation underflow");
            if slot.inode.is_none() && !slot.notifying && slot.reservations == 0 {
                inodes.remove(self.slot);
            }
        }
    }
}

impl core::fmt::Debug for MemoryFs {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MemoryFs")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl FilesystemMountLease for MemoryMountLease {}

impl Drop for MemoryFs {
    fn drop(&mut self) {
        log::info!(
            "releasing decoded {} filesystem ({} file bytes)",
            self.name,
            self.used_bytes.load(AtomicOrdering::Relaxed)
        );
    }
}

impl MemoryFs {
    /// Creates a filesystem without automatic inode timestamps.
    ///
    /// The storage factory and its storage must not re-enter VFS namespace
    /// operations on construction or retirement.
    pub fn create(
        domain: &Arc<VfsDomain>,
        kind: MemoryKind,
        storage: StorageFactory,
    ) -> (Filesystem, Arc<Self>) {
        Self::create_with_clock(domain, kind, storage, None)
    }

    /// Creates a filesystem with an optional wall clock for inode timestamps.
    ///
    /// The clock returns time since the Unix epoch and must not block or
    /// re-enter the VFS. It may run while inode metadata is locked.
    pub fn create_with_clock(
        domain: &Arc<VfsDomain>,
        kind: MemoryKind,
        storage: StorageFactory,
        wall_time: Option<fn() -> Duration>,
    ) -> (Filesystem, Arc<Self>) {
        let (name, fs_type, size_limit, inode_limit) = match kind {
            MemoryKind::Ramfs => ("ramfs", RAMFS_MAGIC, None, None),
            MemoryKind::Devtmpfs => ("devtmpfs", TMPFS_MAGIC, None, None),
            MemoryKind::Tmpfs { bytes, inodes } => ("tmpfs", TMPFS_MAGIC, bytes, inodes),
        };
        let mut created = None;
        let filesystem = Filesystem::try_new_with(domain, |id| {
            let handle = Arc::new_cyclic(|this| Self {
                domain: domain.clone(),
                id,
                self_ref: this.clone(),
                storage,
                wall_time,
                name,
                fs_type,
                size_limit,
                used_bytes: AtomicU64::new(0),
                inode_limit,
                used_inodes: AtomicU64::new(0),
                inodes: RawSpinLock::new_initialized(Slab::new()),
                root: RawSpinLock::new_initialized(None),
                mount_lease: RawSpinLock::new_initialized(Weak::new()),
                #[cfg(feature = "host-test")]
                after_release_unlock_hook: RawSpinLock::new_initialized(None),
            });
            let root_ino = Inode::create(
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
            created = Some(handle.clone());
            Ok(handle)
        })
        .expect("memory filesystem creation is infallible");
        (filesystem, created.expect("memory filesystem handle"))
    }

    fn get(&self, ino: u64) -> InodeHandle {
        let fs = self.self_ref.upgrade().expect("live memory filesystem");
        let inode = self.inodes.lock_irqsave()[ino as usize - 1]
            .inode
            .as_ref()
            .expect("live memory inode")
            .clone();
        InodeHandle::from_raw(fs, inode)
    }

    fn current_file_time(&self) -> Option<FileTime> {
        self.wall_time
            .map(|clock| FileTime::from_duration_saturating(clock()))
    }

    fn record_inode_change(&self, metadata: &mut Metadata) {
        if let Some(now) = self.current_file_time() {
            metadata.ctime = now;
        }
    }

    fn reserve_inode(&self) -> VfsResult<()> {
        self.used_inodes
            .try_update(AtomicOrdering::AcqRel, AtomicOrdering::Acquire, |used| {
                used.checked_add(1)
                    .filter(|next| self.inode_limit.is_none_or(|limit| *next <= limit.get()))
            })
            .map_err(|_| VfsError::StorageFull)?;
        Ok(())
    }

    fn resize_usage(&self, old_len: u64, new_len: u64) -> VfsResult<()> {
        if new_len <= old_len {
            self.used_bytes
                .fetch_sub(old_len - new_len, AtomicOrdering::AcqRel);
            return Ok(());
        }

        let growth = new_len - old_len;
        let mut used = self.used_bytes.load(AtomicOrdering::Acquire);
        loop {
            let new_used = used.checked_add(growth).ok_or(VfsError::StorageFull)?;
            if self.size_limit.is_some_and(|limit| new_used > limit) {
                return Err(VfsError::StorageFull);
            }
            match self.used_bytes.compare_exchange_weak(
                used,
                new_used,
                AtomicOrdering::AcqRel,
                AtomicOrdering::Acquire,
            ) {
                Ok(_) => return Ok(()),
                Err(observed) => used = observed,
            }
        }
    }

    #[cfg(feature = "host-test")]
    #[doc(hidden)]
    pub fn set_after_release_unlock_hook(&self, hook: Option<ReleaseUnlockHook>) {
        let previous =
            core::mem::replace(&mut *self.after_release_unlock_hook.lock_irqsave(), hook);
        drop(previous);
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
        let inode = Inode::create(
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
    fn domain(&self) -> &Arc<VfsDomain> {
        &self.domain
    }

    fn capabilities(&self) -> axfs_ng_vfs::FilesystemCapabilities {
        use axfs_ng_vfs::FilesystemCapabilities;

        FilesystemCapabilities::SHARED_INODE_CACHE
    }

    fn mount_lease(&self) -> Option<Arc<dyn FilesystemMountLease>> {
        let mut installed = self.mount_lease.lock_irqsave();
        if let Some(lease) = installed.upgrade() {
            return Some(lease);
        }
        let lease = Arc::new(MemoryMountLease {
            _filesystem: self.self_ref.upgrade().expect("live memory filesystem"),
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
        // Override dummy_stat_fs (which reports 50 KiB total = 100 blocks * 512 B):
        // BookKeeper / RocksDB / many Java servers refuse to allocate ledger / SST
        // / WAL when File.getUsableSpace() < minUsableSizeForEntryLogCreation
        // (default 1 GiB), throwing NoWritableLedgerDirException from a critical
        // bookie thread that exits the JVM silently. Pulsar standalone died here.
        // Linux tmpfs reports total = total_RAM / 2 by default; we lack a proper
        // accounting layer, so advertise 4 GiB / 4 GiB free with realistic block
        // size, which is enough to unblock every Java server we've hit and remains
        // accurate when the guest VM has >= 2 GiB.
        let size_limit = self.size_limit.unwrap_or(DEFAULT_TMPFS_SIZE);
        let blocks = size_limit.div_ceil(STATFS_BLOCK_SIZE);
        let used_blocks = self
            .used_bytes
            .load(AtomicOrdering::Acquire)
            .div_ceil(STATFS_BLOCK_SIZE);
        let (file_count, free_file_count) = self.inode_limit.map_or((0, 1 << 16), |limit| {
            let total = limit.get();
            (
                total,
                total.saturating_sub(self.used_inodes.load(AtomicOrdering::Acquire)),
            )
        });
        Ok(StatFs {
            fs_type: self.fs_type,
            block_size: STATFS_BLOCK_SIZE as u32,
            blocks,
            blocks_free: blocks.saturating_sub(used_blocks),
            blocks_available: blocks.saturating_sub(used_blocks),
            file_count,
            free_file_count,
            name_length: axfs_ng_vfs::path::MAX_NAME_LEN as _,
            fragment_size: 4096,
        })
    }
}

fn release_inode(fs: &MemoryFs, owned: Option<Arc<Inode>>, ino: u64, nlink: u64) {
    let had_owned = owned.is_some();
    let retired = {
        let mut inodes = fs.inodes.lock_irqsave();
        let slot_idx = ino as usize - 1;
        let slot = &mut inodes[slot_idx];
        debug_assert!(slot.inode.is_some(), "live memory inode missing from slab");
        // Decrement the caller's owned Arc inside the slab lock while the slot
        // still retains its own Arc, so Inode::drop never runs under the lock
        // and concurrent releasers serialize their strong-count observation.
        drop(owned);
        let live = slot.inode.as_ref().expect("live memory inode");
        let should_retire = {
            let mut metadata = live.metadata.lock_irqsave();
            if nlink != 0 && metadata.node_type != NodeType::Directory {
                if metadata.nlink > 1 {
                    fs.used_inodes.fetch_sub(1, AtomicOrdering::AcqRel);
                }
                fs.record_inode_change(&mut metadata);
            }
            metadata.nlink -= nlink;
            metadata.nlink == 0 && Arc::strong_count(live) == 1
        };
        if should_retire {
            // Keep the slab slot reserved while notifying lifecycle observers
            // outside locks (and while any identity reservations remain) so
            // the inode number cannot be reused first.
            slot.inode.take().map(|removed| {
                slot.notifying = true;
                (ino, removed)
            })
        } else {
            None
        }
    };
    #[cfg(feature = "host-test")]
    if had_owned && retired.is_none() {
        let hook = fs.after_release_unlock_hook.lock_irqsave().clone();
        if let Some(hook) = hook {
            hook(ino);
        }
    }
    let _ = had_owned;
    if let Some((ino, removed)) = retired {
        drop(removed);
        fs.domain.notify_inode_retired(fs.id, InodeId::new(ino));
        let mut inodes = fs.inodes.lock_irqsave();
        let slot_idx = ino as usize - 1;
        let slot = &mut inodes[slot_idx];
        slot.notifying = false;
        if slot.inode.is_none() && slot.reservations == 0 {
            inodes.remove(slot_idx);
        }
    }
}

struct DirContent {
    // VFS dentry-cache operations call tmpfs directory ops while holding
    // RawSpinLock guards, so this per-directory map must not use a blocking
    // mutex.
    entries: RawSpinLock<DirectoryNames>,
    next_cookie: AtomicU64,
}

impl Default for DirContent {
    fn default() -> Self {
        Self {
            entries: RawSpinLock::new_initialized(DirectoryNames::default()),
            next_cookie: AtomicU64::new(3),
        }
    }
}

#[derive(Default)]
struct DirectoryNames {
    entries: HashMap<FileName, InodeRef>,
    retiring: bool,
}

impl core::ops::Deref for DirectoryNames {
    type Target = HashMap<FileName, InodeRef>;
    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

impl core::ops::DerefMut for DirectoryNames {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.entries
    }
}

enum NodeContent {
    File(Box<dyn FileStorage>),
    Symlink(String),
    Special,
    Dir(DirContent),
}

struct Inode {
    fs: Weak<MemoryFs>,
    ino: u64,
    metadata: RawSpinLock<Metadata>,
    metadata_lock: InodeLock,
    content: NodeContent,
    // Page-cache and other inode state must survive dentry eviction and hard links.
    user_data: axfs_ng_vfs::RawSpinLock<TypeMap>,
    // Extended attributes belong to the inode so hard links observe the same
    // values. Syscall xattr paths are sleepable and never hold a directory
    // entries guard while acquiring this lock.
    xattrs: Mutex<BTreeMap<Vec<u8>, Vec<u8>>>,
}

impl Inode {
    pub fn create(
        fs: &Arc<MemoryFs>,
        parent: Option<u64>,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
        dir_entries_subclass: u32,
    ) -> VfsResult<InodeHandle> {
        fs.reserve_inode()?;
        let mut user_data = TypeMap::new();
        let content = match spec {
            CreateSpec::Directory => NodeContent::Dir(DirContent::default()),
            CreateSpec::Regular => {
                let quota = QuotaCharge(Arc::downgrade(fs));
                NodeContent::File((fs.storage)(quota, &mut user_data))
            }
            CreateSpec::Symlink { target } => {
                if let Err(error) = fs.resize_usage(0, target.len() as u64) {
                    fs.used_inodes.fetch_sub(1, AtomicOrdering::AcqRel);
                    return Err(error);
                }
                NodeContent::Symlink(target.to_owned())
            }
            _ => NodeContent::Special,
        };
        let now = fs.current_file_time().unwrap_or(FileTime::ZERO);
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
            atime: now,
            mtime: now,
            ctime: now,
        };
        let result = Arc::new(Self {
            fs: Arc::downgrade(fs),
            ino,
            metadata: RawSpinLock::new_initialized(metadata),
            metadata_lock: InodeLock::new(),
            content,
            user_data: axfs_ng_vfs::RawSpinLock::new_initialized(user_data),
            xattrs: Mutex::new_initialized(BTreeMap::new()),
        });
        entry.insert(InodeSlot {
            inode: Some(result.clone()),
            reservations: 0,
            notifying: false,
        });
        drop(inodes);
        let handle = InodeHandle::from_raw(fs.clone(), result);
        if let NodeContent::Dir(dir) = &handle.content {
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
        Ok(handle)
    }

    fn storage(&self) -> VfsResult<&dyn FileStorage> {
        match &self.content {
            NodeContent::File(pages) => Ok(pages.as_ref()),
            _ => Err(VfsError::InvalidInput),
        }
    }

    fn file_len(&self) -> u64 {
        match &self.content {
            NodeContent::File(pages) => pages.len(),
            NodeContent::Symlink(target) => target.len() as u64,
            NodeContent::Special | NodeContent::Dir(_) => 0,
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
        fs.used_inodes.fetch_sub(1, AtomicOrdering::AcqRel);
        fs.used_bytes
            .fetch_sub(self.file_len(), AtomicOrdering::AcqRel);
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
        fs.get(ino).metadata.lock_irqsave().nlink += 1;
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
        fs.reserve_inode()?;
        metadata.nlink += 1;
        fs.record_inode_change(&mut metadata);
        Ok(Self {
            fs,
            ino: inode.ino,
            node_type: metadata.node_type,
            cookie,
        })
    }

    fn get(&self) -> InodeHandle {
        self.fs.get(self.ino)
    }

    fn metadata_for_readdir(&self) -> (u64, NodeType) {
        (self.ino, self.node_type)
    }
}

impl Drop for InodeRef {
    fn drop(&mut self) {
        release_inode(&self.fs, None, self.ino, 1);
    }
}

struct MemoryNode {
    self_ref: Weak<Self>,
    fs: Arc<MemoryFs>,
    inode: InodeHandle,
    this: Option<WeakDirEntry>,
}

/// A concrete native memory inode, not a claim about its pluggable storage.
///
/// The data producer must separately verify the exact storage implementation.
/// Retaining this pin keeps the inode and its quota owner alive across I/O.
pub struct NativeMemoryFilePin {
    node: Arc<MemoryNode>,
}

impl core::fmt::Debug for NativeMemoryFilePin {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("NativeMemoryFilePin")
            .field("inode", &self.node.inode.ino)
            .finish_non_exhaustive()
    }
}

impl NativeMemoryFilePin {
    /// Returns no pin for a foreign provider or a non-regular native inode.
    pub fn acquire(file: &FileNode) -> Option<Self> {
        let node = file
            .inner()
            .clone()
            .into_any()
            .downcast::<MemoryNode>()
            .ok()?;
        // The pin must retain the actual operations object supplied by the
        // caller, not merely another object exposed by a forwarding wrapper.
        if !core::ptr::addr_eq(Arc::as_ptr(file.inner()), Arc::as_ptr(&node))
            || !matches!(&node.inode.content, NodeContent::File(_))
        {
            return None;
        }
        Some(Self { node })
    }

    /// Borrows this exact inode's storage for producer-specific verification.
    pub fn storage(&self) -> VfsResult<&dyn FileStorage> {
        self.node.inode.storage()
    }

    /// Returns the same pinned inode, without a pathname lookup.
    pub fn file(&self) -> FileNode {
        FileNode::new(self.node.clone())
    }
}

impl MemoryNode {
    pub fn new(fs: Arc<MemoryFs>, inode: InodeHandle, this: Option<WeakDirEntry>) -> Arc<Self> {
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

    fn new_entry(
        &self,
        name: &str,
        node_type: NodeType,
        inode: InodeHandle,
    ) -> VfsResult<DirEntry> {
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

    fn clear_dir_entries(inode: &Inode) {
        // Do this from unlink/rename paths while still in normal syscall
        // context. MemoryNode::drop may run during task cleanup, where a
        // blocking directory-entry mutex would panic in might_sleep().
        if let NodeContent::Dir(dir) = &inode.content {
            let retired = {
                let mut names = dir.entries.lock_irqsave();
                core::mem::take(&mut names.entries)
            };
            drop(retired);
        }
    }
}

impl NodeOps for MemoryNode {
    fn inode_user_data(&self) -> Option<&axfs_ng_vfs::RawSpinLock<TypeMap>> {
        Some(&self.inode.user_data)
    }

    fn metadata_lock(&self) -> Option<&InodeLock> {
        Some(&self.inode.metadata_lock)
    }

    fn inode(&self) -> u64 {
        self.inode.ino
    }

    fn metadata(&self) -> VfsResult<Metadata> {
        let mut metadata = self.inode.metadata.lock_irqsave().clone();
        match &self.inode.content {
            NodeContent::Dir(dir) => metadata.size = dir.entries.lock_irqsave().len() as u64,
            _ => metadata.size = self.inode.file_len(),
        }

        // Report resident-page allocation for ramfs regular files only; other
        // node types and the shared tmpfs/devtmpfs mounts keep the existing
        // zero blocks value.
        metadata.blocks = 0;
        if let NodeContent::File(storage) = &self.inode.content
            && self.fs.fs_type == RAMFS_MAGIC
        {
            metadata.blocks = storage.allocated_bytes().div_ceil(STAT_BLOCK_SIZE);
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
        if let Some(ctime) = update.ctime {
            metadata.ctime = ctime;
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
        Some(&*self.inode)
    }

    fn retain_inode_identity(&self) -> Option<InodeIdentityToken> {
        let slot_idx = self.inode.ino as usize - 1;
        let mut inodes = self.fs.inodes.lock_irqsave();
        let slot = inodes.get_mut(slot_idx)?;
        if !slot
            .inode
            .as_ref()
            .is_some_and(|live| self.inode.ptr_eq_arc(live))
        {
            return None;
        }
        slot.reservations = slot
            .reservations
            .checked_add(1)
            .expect("memory inode reservation overflow");
        drop(inodes);
        Some(InodeIdentityToken::new(Arc::new(RamInodeReservation {
            fs: Arc::downgrade(&self.fs),
            slot: slot_idx,
        })))
    }
}

impl SymlinkOps for MemoryNode {
    fn read_link(&self) -> VfsResult<String> {
        match &self.inode.content {
            NodeContent::Symlink(target) => Ok(target.clone()),
            _ => Err(VfsError::InvalidInput),
        }
    }

    fn has_immutable_target(&self) -> bool {
        true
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
    fn lookup_in(
        &self,
        access: axfs_ng_vfs::NamespaceAccess<'_>,
        key: &axfs_ng_vfs::NameKey,
    ) -> VfsResult<DirEntry> {
        access.check_domain(&self.fs.domain)?;
        let dir = self.inode.as_dir()?;
        let (inode, node_type) = {
            let names = dir.entries.lock_irqsave();
            let entry = names.get(key.as_str()).ok_or(VfsError::NotFound)?;
            (entry.get(), entry.node_type)
        };
        self.new_entry(key.as_str(), node_type, inode)
    }

    fn namespace_mut_ops(&self) -> VfsResult<&dyn axfs_ng_vfs::NamespaceDirMutOps> {
        Ok(self)
    }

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
}

impl MemoryNode {
    fn install_link(&self, name: &str, target: &DirEntry) -> VfsResult<DirEntry> {
        let dir = self.inode.as_dir()?;
        let target = target.downcast::<Self>()?;
        if !Arc::ptr_eq(&self.fs, &target.fs) {
            return Err(VfsError::CrossesDevices);
        }
        {
            let entries = dir.entries.lock_irqsave();
            if entries.contains_key(name) {
                return Err(VfsError::AlreadyExists);
            }
        }
        let inode = target.inode.clone();
        let node_type = inode.metadata.lock_irqsave().node_type;
        let cookie = dir.next_cookie.fetch_add(1, AtomicOrdering::Relaxed);
        let link = InodeRef::new_hard_link(self.fs.clone(), &inode, cookie)?;
        let entry = self.new_entry(name, node_type, inode)?;
        let key = name.into();
        let retired = dir.entries.lock_irqsave().insert(key, link);
        drop(retired);
        Ok(entry)
    }

    fn remove_link(&self, name: &str, is_dir: bool) -> VfsResult<()> {
        let dir = self.inode.as_dir()?;

        let (entry, inode) = {
            let mut entries = dir.entries.lock_irqsave();
            let Some(entry) = entries.get(name) else {
                return Err(VfsError::NotFound);
            };
            let inode = entry.get();
            match (&inode.content, is_dir) {
                (NodeContent::Dir(_), false) => return Err(VfsError::IsADirectory),
                (NodeContent::Dir(_), true) => {
                    retire_directory(&inode)?;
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

    fn move_link(
        &self,
        src_name: &str,
        dst_node: &Self,
        dst_name: &str,
    ) -> VfsResult<(u64, Option<u64>)> {
        if !Arc::ptr_eq(&self.fs, &dst_node.fs) {
            return Err(VfsError::CrossesDevices);
        }
        if let Some(target) = {
            let names = dst_node.inode.as_dir()?.entries.lock_irqsave();
            names.get(dst_name).map(InodeRef::get)
        } {
            retire_directory(&target)?;
        }
        let dst_dir = dst_node.inode.as_dir()?;
        let mut src_entry = {
            let mut entries = self.inode.as_dir()?.entries.lock_irqsave();
            entries.remove(src_name).ok_or(VfsError::NotFound)?
        };
        if self.inode.ino != dst_node.inode.ino && src_entry.node_type == NodeType::Directory {
            let inode = src_entry.get();
            let child = inode
                .as_dir()
                .expect("directory entry owns a directory inode");
            let new_parent =
                InodeRef::new(self.fs.clone(), dst_node.inode.ino, NodeType::Directory, 2);
            let old_parent = child.entries.lock_irqsave().insert("..".into(), new_parent);
            drop(old_parent);
        }
        src_entry.cookie = dst_dir.next_cookie.fetch_add(1, AtomicOrdering::Relaxed);
        let source = src_entry.ino;
        let overwritten = {
            let mut entries = dst_dir.entries.lock_irqsave();
            entries.insert(dst_name.into(), src_entry)
        };
        // Use the entries actually removed and replaced, not an earlier
        // lookup. The raw directory locks no longer order publication.
        let replaced = overwritten.as_ref().map(|entry| entry.ino);
        if let Some(entry) = overwritten {
            Self::clear_dir_entries(&entry.get());
            drop(entry);
        }
        Ok((source, replaced))
    }
}
