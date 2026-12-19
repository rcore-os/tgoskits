//! Held native bindings and independently shared merged inode owners.

use alloc::{
    collections::BTreeMap,
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::any::Any;

use ax_sync::{Mutex, RawSpinLock};
use axfs_ng_vfs::{
    DirEntry, FileExtentMap, FileExtentTarget, FileNode, FileRangeOperation, FilesystemOps,
    Location, Metadata, MetadataUpdate, NodeFlags, NodeOps, NodeType, Reference, RegularFileOps,
    SymlinkOps, TypeMap, VfsError, VfsResult, WeakDirEntry, XattrOps, XattrSetMode,
};

use super::{
    OverlayFs,
    copy_up::{open_read, open_write},
};

#[derive(Clone)]
pub(super) enum OverlayBacking {
    Lower {
        selected: Location,
    },
    Upper {
        selected: Location,
    },
    Directory {
        upper: Option<Location>,
        lowers: Arc<[Location]>,
    },
}

impl OverlayBacking {
    pub(super) fn leaf(selected: Location, upper: bool) -> Self {
        if upper {
            Self::Upper { selected }
        } else {
            Self::Lower { selected }
        }
    }

    pub(super) fn selected(&self) -> Option<&Location> {
        match self {
            Self::Lower { selected } | Self::Upper { selected } => Some(selected),
            Self::Directory { upper, lowers } => upper.as_ref().or_else(|| lowers.first()),
        }
    }

    pub(super) fn upper(&self) -> Option<&Location> {
        match self {
            Self::Upper { selected } => Some(selected),
            Self::Directory { upper, .. } => upper.as_ref(),
            Self::Lower { .. } => None,
        }
    }

    pub(super) fn same_binding(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Lower { selected: a }, Self::Lower { selected: b })
            | (Self::Upper { selected: a }, Self::Upper { selected: b }) => a.ptr_eq(b),
            (
                Self::Directory {
                    upper: a,
                    lowers: la,
                },
                Self::Directory {
                    upper: b,
                    lowers: lb,
                },
            ) => match (a, b) {
                (Some(a), Some(b)) => a.ptr_eq(b),
                (None, None) => la.first().zip(lb.first()).is_some_and(|(a, b)| a.ptr_eq(b)),
                _ => false,
            },
            _ => false,
        }
    }
}

/// Inode equality is meaningful only inside one native filesystem. An
/// indexed owner retains the native backing for every key until retirement.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct NativeInode {
    filesystem: usize,
    inode: u64,
    upper: bool,
}

impl NativeInode {
    fn of(location: &Location, upper: bool) -> Self {
        Self {
            filesystem: core::ptr::from_ref(location.entry().filesystem()).cast::<()>() as usize,
            inode: location.inode(),
            upper,
        }
    }
}

#[derive(Default)]
pub(super) struct InodeOwners(Mutex<BTreeMap<NativeInode, Weak<InodeOwner>>>);

struct InodeState {
    upper: Option<Location>,
    copied_slots: Vec<Location>,
    installed_key: Option<NativeInode>,
}

pub(super) struct InodeOwner {
    fs: Weak<OverlayFs>,
    inode: u64,
    user_data: RawSpinLock<TypeMap>,
    origin: Location,
    origin_key: Option<NativeInode>,
    state: Mutex<InodeState>,
}

impl InodeOwners {
    fn select(&self, fs: &Arc<OverlayFs>, binding: &OverlayBacking) -> Arc<InodeOwner> {
        let location = binding.selected().expect("leaf has a backing");
        let upper = binding.upper().is_some();
        let key = NativeInode::of(location, upper);
        let found = self.0.lock().get(&key).cloned();
        let registered = if let Some(owner) = found.and_then(|found| found.upgrade()) {
            // The very lower slot that this owner covered may be revealed
            // later, e.g. after an external removal of its copied upper.
            // That fresh binding must not be given the old upper data.
            if upper
                || !owner
                    .state
                    .lock()
                    .copied_slots
                    .iter()
                    .any(|old| old.ptr_eq(location))
            {
                return owner;
            }
            false
        } else {
            true
        };
        let owner = Arc::new(InodeOwner {
            fs: Arc::downgrade(fs),
            inode: fs.allocate_inode(),
            user_data: RawSpinLock::default(),
            origin: location.clone(),
            origin_key: registered.then_some(key),
            state: Mutex::new(InodeState {
                upper: upper.then(|| location.clone()),
                copied_slots: Vec::new(),
                installed_key: None,
            }),
        });
        if registered {
            self.0.lock().insert(key, Arc::downgrade(&owner));
        }
        owner
    }
}

impl InodeOwner {
    fn current(&self) -> Location {
        self.upper().unwrap_or_else(|| self.origin.clone())
    }

    pub(super) fn upper(&self) -> Option<Location> {
        self.state.lock().upper.clone()
    }

    pub(super) fn copied(
        self: &Arc<Self>,
        fs: &OverlayFs,
        upper: &Location,
        lower: Option<Location>,
    ) {
        let key = NativeInode::of(upper, true);
        {
            let mut state = self.state.lock();
            if state.upper.is_none() {
                state.upper = Some(upper.clone());
                state.installed_key = Some(key);
            }
            if let Some(lower) = lower {
                state.copied_slots.push(lower);
            }
        }
        fs.owners.0.lock().insert(key, Arc::downgrade(self));
    }
}

impl Drop for InodeOwner {
    fn drop(&mut self) {
        if let Some(fs) = self.fs.upgrade() {
            let mut owners = fs.owners.0.lock();
            for key in [self.origin_key, self.state.get_mut().installed_key]
                .into_iter()
                .flatten()
            {
                if owners
                    .get(&key)
                    .is_some_and(|owner| core::ptr::eq(owner.as_ptr(), self))
                {
                    owners.remove(&key);
                }
            }
        }
    }
}

pub(super) struct OverlayFile {
    pub(super) fs: Arc<OverlayFs>,
    pub(super) this: WeakDirEntry,
    pub(super) binding: Mutex<OverlayBacking>,
    pub(super) owner: Arc<InodeOwner>,
}

impl OverlayFile {
    pub(super) fn entry(
        fs: &Arc<OverlayFs>,
        binding: OverlayBacking,
        reference: Reference,
    ) -> VfsResult<DirEntry> {
        let kind = binding.selected().expect("leaf has a backing").node_type();
        let owner = fs.owners.select(fs, &binding);
        let build = |this| {
            Arc::new(Self {
                fs: fs.clone(),
                this,
                binding: Mutex::new(binding),
                owner,
            })
        };
        Ok(match kind {
            NodeType::RegularFile => {
                DirEntry::new_file_cyclic(|this| FileNode::new(build(this)), reference)
            }
            NodeType::Symlink => DirEntry::new_symlink_cyclic(|this| build(this), reference),
            special => {
                DirEntry::new_special_cyclic(|this| build(this), special.try_into()?, reference)
            }
        })
    }

    pub(super) fn current(&self) -> Location {
        self.owner.current()
    }
}

impl NodeOps for OverlayFile {
    fn inode(&self) -> u64 {
        self.owner.inode
    }

    fn metadata(&self) -> VfsResult<Metadata> {
        let mut metadata = self.current().metadata()?;
        metadata.inode = self.inode();
        Ok(metadata)
    }

    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()> {
        self.ensure_upper()?.update_metadata(update)
    }

    fn touch_atime(&self, atime: core::time::Duration) -> VfsResult<()> {
        if let Some(upper) = self.owner.upper() {
            return upper.touch_atime(atime);
        }
        Ok(())
    }

    fn filesystem(&self) -> &dyn FilesystemOps {
        self.fs.as_ref()
    }

    fn sync(&self, data_only: bool) -> VfsResult<()> {
        self.current().sync(data_only)
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }

    fn flags(&self) -> NodeFlags {
        (self.current().flags() & !NodeFlags::ALWAYS_CACHE) | NodeFlags::NON_CACHEABLE
    }

    fn inode_user_data(&self) -> Option<&RawSpinLock<TypeMap>> {
        Some(&self.owner.user_data)
    }

    fn xattr_ops(&self) -> Option<&dyn XattrOps> {
        Some(self)
    }

    /// Every mutating entry point (`write_at`, `append`, `set_len`,
    /// `operate_range`, and `O_TRUNC` via `set_len`) routes through the upper
    /// inode's lock (`open_write(self.ensure_upper()?)`), clearing set-id bits
    /// atomically under the upper inode's lock. Skipping the outer RMW avoids
    /// racing with concurrent metadata updates on the upper inode.
    fn clear_privs_override(&self) -> VfsResult<bool> {
        Ok(true)
    }

    /// Mutating entry points delegate through `open_write(self.ensure_upper()?)`,
    /// which updates `mtime` on the upper inode after copy-up succeeds; skipping
    /// the outer `touch_file_modified_time_locked` prevents premature copy-up.
    fn write_timestamps_override(&self) -> bool {
        true
    }

    fn cache_backing_location(&self) -> Option<Location> {
        self.owner.upper()
    }
}

impl XattrOps for OverlayFile {
    fn get_xattr(&self, name: &[u8]) -> VfsResult<Vec<u8>> {
        self.current().get_xattr(name)
    }

    fn list_xattrs(&self) -> VfsResult<Vec<Vec<u8>>> {
        self.current().list_xattrs()
    }

    fn set_xattr(&self, name: &[u8], value: &[u8], mode: XattrSetMode) -> VfsResult<()> {
        self.ensure_upper()?.set_xattr(name, value, mode)
    }

    fn remove_xattr(&self, name: &[u8]) -> VfsResult<()> {
        self.current().get_xattr(name)?;
        self.ensure_upper()?.remove_xattr(name)
    }
}

impl SymlinkOps for OverlayFile {
    fn read_link(&self) -> VfsResult<String> {
        self.current().read_link()
    }

    fn has_immutable_target(&self) -> bool {
        self.current()
            .entry()
            .as_symlink()
            .is_ok_and(|link| link.has_immutable_target())
    }
}

impl RegularFileOps for OverlayFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        self.read_without_atime(buf, offset)
    }

    fn read_without_atime(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        open_read(self.current())?.backend()?.read_at(buf, offset)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        open_write(self.ensure_upper()?)?.write_at(buf, offset)
    }

    fn write_at_preserving_privs(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        open_write(self.ensure_upper()?)?.write_at_preserving_privs(buf, offset)
    }

    fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
        open_write(self.ensure_upper()?)?.append_at_end(buf)
    }

    fn append_preserving_privs(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
        open_write(self.ensure_upper()?)?.append_at_end_preserving_privs(buf)
    }

    fn validate_set_len(&self, len: u64) -> VfsResult<()> {
        if let Some(upper) = self.owner.upper() {
            return upper.entry().as_file()?.validate_set_len(len);
        }
        if self.current().node_type() != NodeType::RegularFile {
            return Err(VfsError::InvalidInput);
        }
        if self.fs.work_dir.is_none() {
            return Err(VfsError::ReadOnlyFilesystem);
        }
        Ok(())
    }

    fn set_len(&self, len: u64) -> VfsResult<()> {
        open_write(self.ensure_upper()?)?.set_len(len)
    }

    fn set_len_preserving_privs(&self, len: u64) -> VfsResult<()> {
        open_write(self.ensure_upper()?)?.set_len_preserving_privs(len)
    }

    /// Forwards range validation to the materialized upper file when present.
    ///
    /// Before copy-up (`upper` is `None`), the upper filesystem does not expose
    /// a file-free range-operation capability query (and backends such as ext4
    /// depend on per-inode flags like `EXT4_EXTENTS_FL`). After checking that
    /// this overlay has a writable upper layer and valid range bounds, backend
    /// validation is deferred to `open_write(self.ensure_upper()?)?.operate_range(...)`;
    /// `clear_privs_override()` and `write_timestamps_override()` already suppress
    /// outer metadata side effects until the upper file itself validates.
    fn validate_range_operation(
        &self,
        offset: u64,
        len: u64,
        operation: FileRangeOperation,
    ) -> VfsResult<()> {
        if let Some(upper) = self.owner.upper() {
            return upper
                .entry()
                .as_file()?
                .validate_range_operation(offset, len, operation);
        }
        if self.current().node_type() != NodeType::RegularFile {
            return Err(VfsError::OperationNotSupported);
        }
        if self.fs.work_dir.is_none() {
            return Err(VfsError::ReadOnlyFilesystem);
        }
        if len == 0 {
            return Err(VfsError::InvalidInput);
        }
        offset.checked_add(len).ok_or(VfsError::FileTooLarge)?;
        Ok(())
    }

    fn operate_range(&self, offset: u64, len: u64, operation: FileRangeOperation) -> VfsResult<()> {
        open_write(self.ensure_upper()?)?.operate_range(offset, len, operation)
    }

    fn operate_range_preserving_privs(
        &self,
        offset: u64,
        len: u64,
        operation: FileRangeOperation,
    ) -> VfsResult<()> {
        open_write(self.ensure_upper()?)?.operate_range_preserving_privs(offset, len, operation)
    }

    fn map_extents(
        &self,
        offset: u64,
        len: u64,
        target: FileExtentTarget,
        extent_limit: usize,
    ) -> VfsResult<FileExtentMap> {
        self.current()
            .entry()
            .as_file()?
            .map_extents(offset, len, target, extent_limit)
    }
}
