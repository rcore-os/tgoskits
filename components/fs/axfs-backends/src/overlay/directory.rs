//! Same-domain merged lookup and directory snapshots.

use alloc::{
    collections::BTreeSet,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use core::any::Any;

use ax_sync::{Mutex, RawSpinLock};
use axfs_ng_vfs::{
    DirEntry, DirEntrySink, DirNode, DirNodeOps, DirectoryCursor, FileExtentMap, FileExtentTarget,
    FilesystemOps, InodeIdentityToken, InodeLock, Location, Metadata, MetadataUpdate, NameKey,
    NamespaceAccess, NamespaceDirMutOps, NamespaceLookupPolicy, NodeFlags, NodeOps, NodeType,
    Reference, TypeMap, VfsError, VfsResult, WeakDirEntry, XattrOps, XattrSetMode,
};

use super::{
    OPAQUE_MARKER_NAME, OverlayFs, WHITEOUT_DEVICE,
    backing::{OverlayBacking, OverlayFile},
    copy_up::{apply_upper_metadata_raw, touch_upper_atime_raw},
    owner::InodeOwner,
};

pub(super) struct OverlayDir {
    pub(super) fs: Arc<OverlayFs>,
    pub(super) this: WeakDirEntry,
    pub(super) backing: Mutex<OverlayBacking>,
    pub(super) owner: Arc<InodeOwner>,
}

pub(super) fn lookup_native(
    access: NamespaceAccess<'_>,
    directory: &Location,
    name: &str,
) -> VfsResult<Option<Location>> {
    access.check_domain(directory.mountpoint().domain())?;
    match directory.entry().as_dir()?.lookup_in(access, name) {
        // The layer root was resolved at mount time. Do not cross a
        // subsequently installed mount over a native child slot.
        Ok(entry) => Ok(Some(Location::new(directory.mountpoint().clone(), entry))),
        Err(VfsError::NotFound) => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn is_whiteout(location: &Location) -> VfsResult<bool> {
    Ok(location.node_type() == NodeType::CharacterDevice
        && location.metadata()?.rdev == WHITEOUT_DEVICE)
}

pub(super) fn is_opaque(access: NamespaceAccess<'_>, directory: &Location) -> VfsResult<bool> {
    Ok(lookup_native(access, directory, OPAQUE_MARKER_NAME)?.is_some())
}

impl OverlayDir {
    pub(super) fn entry(
        fs: Arc<OverlayFs>,
        upper: Option<Location>,
        lowers: Arc<[Location]>,
        reference: Reference,
    ) -> DirEntry {
        let owner = fs.owners.select_dir(&fs, upper.as_ref(), &lowers);
        let backing = OverlayBacking::Directory { upper, lowers };
        DirEntry::new_dir(
            |this| {
                DirNode::new(Arc::new(Self {
                    fs,
                    this,
                    backing: Mutex::new_initialized(backing),
                    owner,
                }))
            },
            reference,
        )
    }

    pub(super) fn upper(&self) -> Option<Location> {
        self.owner
            .upper()
            .or_else(|| self.backing.lock().upper().cloned())
    }

    fn selected(&self) -> VfsResult<Location> {
        if let Some(upper) = self.owner.upper() {
            return Ok(upper);
        }
        self.backing
            .lock()
            .selected()
            .cloned()
            .ok_or(VfsError::BadState)
    }

    pub(super) fn lowers(&self) -> Arc<[Location]> {
        let backing = self.backing.lock();
        let OverlayBacking::Directory { lowers, .. } = &*backing else {
            unreachable!("directory backing")
        };
        lowers.clone()
    }

    pub(super) fn visible_lowers(&self, access: NamespaceAccess<'_>) -> VfsResult<Vec<Location>> {
        if let Some(upper) = self.upper()
            && is_opaque(access, &upper)?
        {
            return Ok(Vec::new());
        }
        let mut layers = Vec::new();
        for lower in self.lowers().iter() {
            layers.push(lower.clone());
            if is_opaque(access, lower)? {
                break;
            }
        }
        Ok(layers)
    }

    /// Selects lower contribution ignoring a whiteout at the queried upper slot.
    pub(super) fn lower_at(
        &self,
        access: NamespaceAccess<'_>,
        name: &str,
    ) -> VfsResult<Option<Location>> {
        for lower in self.visible_lowers(access)? {
            if let Some(child) = lookup_native(access, &lower, name)? {
                return if is_whiteout(&child)? {
                    Ok(None)
                } else {
                    Ok(Some(child))
                };
            }
        }
        Ok(None)
    }

    pub(super) fn select(
        &self,
        access: NamespaceAccess<'_>,
        name: &str,
    ) -> VfsResult<Option<OverlayBacking>> {
        access.check_domain(&self.fs.domain)?;
        if name == OPAQUE_MARKER_NAME {
            return Ok(None);
        }
        let upper = match self.upper() {
            Some(parent) => lookup_native(access, &parent, name)?,
            None => None,
        };
        if let Some(upper) = &upper {
            if is_whiteout(upper)? {
                return Ok(None);
            }
            if !upper.is_dir() {
                return Ok(Some(OverlayBacking::leaf(upper.clone(), true)));
            }
        }
        let mut lowers = Vec::new();
        for parent in self.visible_lowers(access)? {
            let Some(lower) = lookup_native(access, &parent, name)? else {
                continue;
            };
            if is_whiteout(&lower)? {
                break;
            }
            if !lower.is_dir() {
                if upper.is_none() && lowers.is_empty() {
                    return Ok(Some(OverlayBacking::leaf(lower, false)));
                }
                break;
            }
            lowers.push(lower);
        }
        if upper.is_none() && lowers.is_empty() {
            return Ok(None);
        }
        Ok(Some(OverlayBacking::Directory {
            upper,
            lowers: lowers.into(),
        }))
    }

    pub(super) fn build(
        &self,
        access: NamespaceAccess<'_>,
        name: &str,
        backing: OverlayBacking,
    ) -> VfsResult<DirEntry> {
        let parent = self.this.upgrade().ok_or(VfsError::BadState)?;
        let reference = Reference::new(Some(parent), name.to_string());
        match backing {
            OverlayBacking::Directory { upper, lowers } => {
                Ok(Self::entry(self.fs.clone(), upper, lowers, reference))
            }
            binding => OverlayFile::entry(&self.fs, access, binding, reference),
        }
    }

    pub(super) fn new_upper_entry(
        &self,
        access: NamespaceAccess<'_>,
        name: &str,
        location: Location,
    ) -> VfsResult<DirEntry> {
        let binding = if location.is_dir() {
            let mut lowers = Vec::new();
            for parent in self.visible_lowers(access)? {
                if let Some(child) = lookup_native(access, &parent, name)? {
                    if !child.is_dir() {
                        break;
                    }
                    lowers.push(child);
                }
            }
            OverlayBacking::Directory {
                upper: Some(location),
                lowers: lowers.into(),
            }
        } else {
            OverlayBacking::leaf(location, true)
        };
        self.build(access, name, binding)
    }

    fn native_names(
        access: NamespaceAccess<'_>,
        layer: &Location,
        names: &mut BTreeSet<String>,
    ) -> VfsResult<()> {
        if let Ok(overlay) = layer.entry().downcast::<Self>() {
            names.extend(overlay.visible_names(access)?);
            return Ok(());
        }
        layer.read_dir(DirectoryCursor::START, &mut |name: &[u8], _, _, _| {
            if let Ok(name) = core::str::from_utf8(name)
                && !matches!(name, "." | ".." | OPAQUE_MARKER_NAME)
            {
                names.insert(name.to_string());
            }
            true
        })?;
        Ok(())
    }

    fn visible_names(&self, access: NamespaceAccess<'_>) -> VfsResult<Vec<String>> {
        let mut candidates = BTreeSet::new();
        if let Some(upper) = self.upper() {
            Self::native_names(access, &upper, &mut candidates)?;
        }
        for lower in self.visible_lowers(access)? {
            Self::native_names(access, &lower, &mut candidates)?;
        }
        let mut visible = Vec::new();
        for name in candidates {
            if self.select(access, &name)?.is_some() {
                visible.push(name);
            }
        }
        Ok(visible)
    }
}

impl NodeOps for OverlayDir {
    fn inode(&self) -> u64 {
        self.owner.inode()
    }
    fn metadata(&self) -> VfsResult<Metadata> {
        let mut metadata = self.selected()?.metadata()?;
        metadata.inode = self.inode();
        Ok(metadata)
    }
    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()> {
        apply_upper_metadata_raw(&self.ensure_upper()?, update)
    }

    fn touch_atime(&self, atime: axfs_ng_vfs::FileTime) -> VfsResult<()> {
        let Some(upper) = self.upper() else {
            return Ok(());
        };
        touch_upper_atime_raw(&upper, atime)
    }
    fn filesystem(&self) -> &dyn FilesystemOps {
        self.fs.as_ref()
    }
    fn sync(&self, data_only: bool) -> VfsResult<()> {
        match self.upper() {
            Some(upper) => upper.sync(data_only),
            None => Ok(()),
        }
    }
    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE
    }
    fn inode_user_data(&self) -> Option<&RawSpinLock<TypeMap>> {
        Some(&self.owner.user_data)
    }
    fn retain_inode_identity(&self) -> Option<InodeIdentityToken> {
        Some(self.owner.retain_identity())
    }
    fn metadata_lock(&self) -> Option<&InodeLock> {
        Some(&self.owner.metadata_lock)
    }
    fn xattr_ops(&self) -> Option<&dyn XattrOps> {
        Some(self)
    }
}

impl XattrOps for OverlayDir {
    fn get_xattr(&self, name: &[u8]) -> VfsResult<Vec<u8>> {
        self.selected()?.get_xattr(name)
    }
    fn list_xattrs(&self) -> VfsResult<Vec<Vec<u8>>> {
        self.selected()?.list_xattrs()
    }
    fn set_xattr(&self, name: &[u8], value: &[u8], mode: XattrSetMode) -> VfsResult<()> {
        self.ensure_upper()?.set_xattr(name, value, mode)
    }
    fn remove_xattr(&self, name: &[u8]) -> VfsResult<()> {
        self.selected()?.get_xattr(name)?;
        self.ensure_upper()?.remove_xattr(name)
    }
}

impl DirNodeOps for OverlayDir {
    fn namespace_lookup_policy(&self, _: &str) -> NamespaceLookupPolicy {
        // Native layer mutations update their own directory index.
        NamespaceLookupPolicy::Revalidate
    }

    fn namespace_mut_ops(&self) -> VfsResult<&dyn NamespaceDirMutOps> {
        Ok(self)
    }

    fn lookup_in(&self, access: NamespaceAccess<'_>, name: &NameKey) -> VfsResult<DirEntry> {
        let backing = self
            .select(access, name.as_str())?
            .ok_or(VfsError::NotFound)?;
        self.build(access, name.as_str(), backing)
    }

    fn revalidate_child_in(
        &self,
        access: NamespaceAccess<'_>,
        key: &NameKey,
        expected: &DirEntry,
    ) -> VfsResult<bool> {
        let Some(actual) = self.select(access, key.as_str())? else {
            return Ok(false);
        };
        access.defer_drop(actual.clone());
        if let Ok(dir) = expected.downcast::<Self>() {
            let mut binding = dir.backing.lock();
            if !binding.same_binding(&actual) {
                return Ok(false);
            }
            // The authoritative directory is unchanged; refresh secondary
            // lower contributions without replacing its merged identity.
            access.defer_drop(core::mem::replace(&mut *binding, actual));
            return Ok(true);
        }
        let file = expected.downcast::<OverlayFile>()?;
        if !file.binding.lock().same_binding(&actual) {
            return Ok(false);
        }
        file.owner.verify_private_backing_in(&self.fs, access)?;
        Ok(true)
    }

    fn read_dir(&self, cursor: DirectoryCursor, sink: &mut dyn DirEntrySink) -> VfsResult<usize> {
        let read = self.fs.domain.read_namespace();
        let access = read.access();
        let parent = self.this.upgrade().ok_or(VfsError::BadState)?;
        let mut entries = Vec::new();
        for (index, name) in self
            .visible_names(access)?
            .into_iter()
            .enumerate()
            .skip(cursor.offset() as usize)
        {
            let entry = parent.as_dir()?.lookup_in(access, &name)?;
            entries.push((
                name,
                entry.inode(),
                entry.node_type(),
                DirectoryCursor::new(index as u64 + 1),
            ));
            access.defer_drop(entry);
        }
        drop(read);
        Ok(entries
            .into_iter()
            .take_while(|(name, ino, kind, cookie)| {
                sink.accept(name.as_bytes(), *ino, *kind, *cookie)
            })
            .count())
    }

    fn has_children_in(&self, access: NamespaceAccess<'_>) -> VfsResult<bool> {
        Ok(!self.visible_names(access)?.is_empty())
    }

    fn map_extents(
        &self,
        offset: u64,
        len: u64,
        target: FileExtentTarget,
        extent_limit: usize,
    ) -> VfsResult<FileExtentMap> {
        self.selected()?
            .entry()
            .as_dir()?
            .inner()
            .map_extents(offset, len, target, extent_limit)
    }
}

impl OverlayDir {
    pub(super) fn mark_removed(&self) {
        self.owner.mark_dir_removed(&self.fs);
    }
}
