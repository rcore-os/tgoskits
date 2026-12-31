mod image;
mod source;

use alloc::{
    boxed::Box,
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{any::Any, fmt};

use ax_block::{BlockDevice, BlockResult, block::BlockRegion, os::sync::Mutex};
use ax_fs_ng::{
    BlockFilesystemType,
    block_filesystem::{self, BlockFilesystemAccess, BlockFilesystemBackend},
};
use axfs_ng_vfs::{
    CacheHost, DirEntry, DirEntrySink, DirNode, DirNodeOps, DirectoryCursor, DirectoryReadState,
    FileNode, Filesystem, FilesystemCapabilities, FilesystemId, FilesystemMountLease,
    FilesystemOps, Metadata, MetadataUpdate, NameKey, NamespaceAccess, NodeFlags, NodeOps,
    NodeType, RawSpinLock, Reference, RegularFileOps, StatFs, SymlinkOps, VfsDomain, VfsError,
    VfsResult, WeakDirEntry, XattrOps, XattrSetMode,
};

use self::{
    image::{Image, Inode, InodeData},
    source::ImageSource,
};

struct SquashfsBackend;

impl BlockFilesystemBackend for SquashfsBackend {
    fn probe(&self, device: &mut dyn BlockDevice, region: BlockRegion) -> BlockResult<bool> {
        if region.num_blocks() == 0 || device.block_size() < 96 {
            return Ok(false);
        }
        let mut header = Vec::new();
        header
            .try_reserve_exact(device.block_size())
            .map_err(|_| ax_block::BlockError::NoMemory)?;
        header.resize(device.block_size(), 0);
        device.read_block(region.start_lba, &mut header)?;
        Ok(&header[..4] == b"hsqs")
    }

    fn read_uuid(
        &self,
        _device: &mut dyn BlockDevice,
        _region: BlockRegion,
    ) -> VfsResult<Option<String>> {
        Ok(None)
    }

    fn mount(
        &self,
        domain: &Arc<VfsDomain>,
        device: alloc::boxed::Box<dyn BlockDevice>,
        region: BlockRegion,
        access: BlockFilesystemAccess,
        cache: Arc<dyn CacheHost>,
    ) -> VfsResult<Filesystem> {
        access.restrict_read_only()?;
        open(domain, ImageSource::new(device, region)?, cache, access)
    }
}

/// Registers the read-only SquashFS backend selected by the embedding runtime.
pub fn register_squashfs() -> VfsResult<()> {
    block_filesystem::register(BlockFilesystemType::new("squashfs"), &SquashfsBackend)
}

const READ_ONLY: VfsError = VfsError::ReadOnlyFilesystem;

struct SquashFs {
    domain: Arc<VfsDomain>,
    self_ref: Weak<Self>,
    image: Image,
    root_inode: Inode,
    root: RawSpinLock<Option<WeakDirEntry>>,
    mount_lease: Mutex<Weak<SquashFsMountLease>>,
    id: FilesystemId,
    cache: Arc<dyn CacheHost>,
    access: BlockFilesystemAccess,
}

fn open(
    domain: &Arc<VfsDomain>,
    source: ImageSource,
    cache: Arc<dyn CacheHost>,
    access: BlockFilesystemAccess,
) -> VfsResult<Filesystem> {
    let image = Image::open(source)?;
    let root_inode = image.inode(image.root)?;
    if root_inode.metadata.node_type != NodeType::Directory {
        return Err(VfsError::FilesystemCorrupted);
    }
    Filesystem::try_new_with(domain, |id| {
        Ok(Arc::new_cyclic(|this| SquashFs {
            domain: domain.clone(),
            self_ref: this.clone(),
            image,
            root_inode,
            root: RawSpinLock::new_initialized(None),
            mount_lease: Mutex::new_initialized(Weak::new()),
            id,
            cache,
            access,
        }))
    })
}

impl fmt::Debug for SquashFs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SquashFs").finish_non_exhaustive()
    }
}

#[derive(Debug)]
struct SquashFsMountLease(Arc<SquashFs>);

impl FilesystemMountLease for SquashFsMountLease {}

impl Drop for SquashFsMountLease {
    fn drop(&mut self) {
        let installed = self.0.mount_lease.lock();
        if installed.strong_count() != 0 {
            return;
        }
        // Page-cache records retain the inode, which owns the loop binding.
        // Retire them only after the last mount and its open locations leave.
        if let Err(error) = self.0.cache.retire_filesystem(self.0.id) {
            log::error!("failed to retire final SquashFS mount cache: {error:?}");
        }
        // VFS retires directory caches before releasing this resource lease.
    }
}

impl FilesystemOps for SquashFs {
    fn domain(&self) -> &Arc<VfsDomain> {
        &self.domain
    }

    fn name(&self) -> &str {
        "squashfs"
    }

    fn capabilities(&self) -> FilesystemCapabilities {
        // On-disk inode numbers identify the same data through every hard link.
        FilesystemCapabilities::SHARED_INODE_CACHE
    }

    fn is_readonly(&self) -> bool {
        true
    }

    fn remount_read_write(&self) -> VfsResult<()> {
        // Linux checks source authority before the immutable format's callback.
        if self.access.source_read_only()? {
            Err(VfsError::PermissionDenied)
        } else {
            Ok(())
        }
    }

    fn mount_lease(&self) -> Option<Arc<dyn FilesystemMountLease>> {
        let mut installed = self.mount_lease.lock();
        if let Some(lease) = installed.upgrade() {
            return Some(lease);
        }
        let lease = Arc::new(SquashFsMountLease(
            self.self_ref.upgrade().expect("live SquashFS owner"),
        ));
        *installed = Arc::downgrade(&lease);
        Some(lease)
    }

    fn root_dir(&self) -> DirEntry {
        if let Some(root) = self
            .root
            .lock_irqsave()
            .as_ref()
            .and_then(WeakDirEntry::upgrade)
        {
            return root;
        }
        let fs = self.self_ref.upgrade().expect("live SquashFS owner");
        let inode = self.root_inode.clone();
        let root = DirEntry::new_dir(
            |entry| {
                DirNode::new(Arc::new(SquashNode {
                    fs,
                    inode,
                    entry: Some(entry),
                }))
            },
            Reference::root(),
        );
        let mut cache = self.root.lock_irqsave();
        if let Some(published) = cache.as_ref().and_then(WeakDirEntry::upgrade) {
            return published;
        }
        *cache = Some(root.downgrade());
        root
    }

    fn stat(&self) -> VfsResult<StatFs> {
        let block_size = u64::from(self.image.block_size);
        Ok(StatFs {
            fs_type: 0x7371_7368,
            block_size: self.image.block_size,
            blocks: self.image.bytes_used.div_ceil(block_size),
            blocks_free: 0,
            blocks_available: 0,
            file_count: u64::from(self.image.inode_count),
            free_file_count: 0,
            name_length: 256,
            fragment_size: self.image.block_size,
        })
    }
}

struct SquashNode {
    fs: Arc<SquashFs>,
    inode: Inode,
    entry: Option<WeakDirEntry>,
}

impl NodeOps for SquashNode {
    fn inode(&self) -> u64 {
        self.inode.metadata.inode
    }

    fn metadata(&self) -> VfsResult<Metadata> {
        Ok(self.inode.metadata.clone())
    }

    fn update_metadata(&self, _: MetadataUpdate) -> VfsResult<()> {
        Err(READ_ONLY)
    }

    fn filesystem(&self) -> &dyn FilesystemOps {
        &*self.fs
    }

    fn sync(&self, _: bool) -> VfsResult<()> {
        Ok(())
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::BLOCKING
    }

    fn xattr_ops(&self) -> Option<&dyn XattrOps> {
        Some(self)
    }
}

impl DirNodeOps for SquashNode {
    fn open_directory_read_state(&self) -> VfsResult<Box<dyn DirectoryReadState>> {
        Ok(Box::new(self.fs.image.directory_reader(&self.inode)?))
    }

    fn read_dir(&self, cursor: DirectoryCursor, sink: &mut dyn DirEntrySink) -> VfsResult<usize> {
        let mut reader = self.fs.image.directory_reader(&self.inode)?;
        self.read_dir_with_state(&mut reader, cursor, sink)
    }

    fn read_dir_with_state(
        &self,
        state: &mut dyn DirectoryReadState,
        cursor: DirectoryCursor,
        sink: &mut dyn DirEntrySink,
    ) -> VfsResult<usize> {
        let reader = state
            .as_any_mut()
            .downcast_mut::<image::DirectoryReader>()
            .ok_or(VfsError::InvalidInput)?;
        let InodeData::Directory { parent, .. } = self.inode.data else {
            return Err(VfsError::NotADirectory);
        };
        let mut count = 0;
        let mut emit = |at: u64, name: &[u8], inode, kind| {
            if at <= cursor.offset() {
                return true;
            }
            if !sink.accept(name, inode, kind, DirectoryCursor::new(at)) {
                return false;
            }
            count += 1;
            true
        };
        let parent = if self
            .entry
            .as_ref()
            .and_then(WeakDirEntry::upgrade)
            .is_some_and(|entry| entry.parent().is_none())
        {
            self.inode()
        } else {
            u64::from(parent)
        };
        if emit(1, b".", self.inode(), NodeType::Directory)
            && emit(2, b"..", parent, NodeType::Directory)
        {
            let skip = cursor.offset().saturating_sub(2);
            let mut next = cursor.offset().max(2);
            reader.visit(&self.fs.image, &self.inode, skip, |child| {
                next += 1;
                emit(next, &child.name, u64::from(child.inode), child.kind)
            })?;
        }
        Ok(count)
    }

    fn directory_end_cursor(&self) -> VfsResult<DirectoryCursor> {
        let mut count = 2;
        self.fs.image.directory(&self.inode, |_| {
            count += 1;
            true
        })?;
        Ok(DirectoryCursor::new(count))
    }

    fn lookup_in(&self, access: NamespaceAccess<'_>, name: &NameKey) -> VfsResult<DirEntry> {
        access.check_domain(&self.fs.domain)?;
        let name = name.as_str();
        let mut found = None;
        self.fs.image.directory(&self.inode, |child| {
            if child.name != name.as_bytes() {
                return true;
            }
            found = Some(child);
            false
        })?;
        let found = found.ok_or(VfsError::NotFound)?;
        let inode = self.fs.image.inode(found.reference)?;
        if inode.metadata.inode != u64::from(found.inode) || inode.metadata.node_type != found.kind
        {
            return Err(VfsError::FilesystemCorrupted);
        }
        let fs = self.fs.clone();
        let reference = Reference::new(
            self.entry.as_ref().and_then(WeakDirEntry::upgrade),
            String::from(name),
        );
        Ok(if found.kind == NodeType::Directory {
            DirEntry::new_dir(
                |entry| {
                    DirNode::new(Arc::new(Self {
                        fs,
                        inode,
                        entry: Some(entry),
                    }))
                },
                reference,
            )
        } else {
            let node = Arc::new(Self {
                fs,
                inode,
                entry: None,
            });
            match found.kind {
                NodeType::RegularFile => DirEntry::new_file(FileNode::new(node), reference),
                NodeType::Symlink => DirEntry::new_symlink(node, reference),
                special => DirEntry::new_special(node, special.try_into()?, reference),
            }
        })
    }

    fn namespace_mut_ops(&self) -> VfsResult<&dyn axfs_ng_vfs::NamespaceDirMutOps> {
        Err(READ_ONLY)
    }
}

impl SymlinkOps for SquashNode {
    fn read_link(&self) -> VfsResult<String> {
        let InodeData::Symlink(target) = &self.inode.data else {
            return Err(VfsError::InvalidInput);
        };
        String::from_utf8(target.to_vec()).map_err(|_| VfsError::FilesystemCorrupted)
    }

    fn read_link_cached(&self) -> Option<String> {
        let InodeData::Symlink(target) = &self.inode.data else {
            return None;
        };
        String::from_utf8(target.to_vec()).ok()
    }
}

impl RegularFileOps for SquashNode {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        match &self.inode.data {
            InodeData::File { .. } => self.fs.image.read_file(&self.inode, offset, buf),
            _ => Err(VfsError::InvalidInput),
        }
    }

    fn write_at(&self, _: &[u8], _: u64) -> VfsResult<usize> {
        Err(READ_ONLY)
    }

    fn append(&self, _: &[u8]) -> VfsResult<(usize, u64)> {
        Err(READ_ONLY)
    }

    fn set_len(&self, _: u64) -> VfsResult<()> {
        Err(READ_ONLY)
    }
}

impl XattrOps for SquashNode {
    fn get_xattr(&self, name: &[u8]) -> VfsResult<Vec<u8>> {
        self.fs.image.find_xattr(&self.inode, name)
    }

    fn list_xattrs(&self) -> VfsResult<Vec<Vec<u8>>> {
        self.fs.image.list_xattrs(&self.inode)
    }

    fn set_xattr(&self, _: &[u8], _: &[u8], _: XattrSetMode) -> VfsResult<()> {
        Err(READ_ONLY)
    }

    fn remove_xattr(&self, _: &[u8]) -> VfsResult<()> {
        Err(READ_ONLY)
    }
}
