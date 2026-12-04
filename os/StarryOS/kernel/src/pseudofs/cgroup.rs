use alloc::{string::ToString, sync::Arc, vec::Vec};
use core::{any::Any, time::Duration};

use ax_cgroup::{CgroupError, CgroupNode};
use axfs_ng_vfs::{
    CreateAttr, CreateSpec, DirEntry, DirEntrySink, DirMutOps, DirNode, DirNodeOps,
    DirectoryCursor, FileNode, Filesystem, FilesystemOps, Location, Metadata, MetadataUpdate,
    NodeFlags, NodeOps, NodePermission, NodeType, OpenAccess, Reference, RegularFileOps,
    RenameOptions, VfsError, VfsResult, WeakDirEntry,
    path::{DOT, DOTDOT},
};
use inherit_methods_macro::inherit_methods;

use super::{DirMaker, DirectRwFsFileOps, SimpleFs, SimpleFsNode, SpecialFsFile};
use crate::sync::RawSpinLock;

const CGROUP2_SUPER_MAGIC: u32 = 0x6367_7270;

#[derive(Clone, Copy)]
#[repr(usize)]
enum CgroupFileKind {
    Controllers,
    Procs,
    SubtreeControl,
    PidsMax,
    PidsCurrent,
    PidsPeak,
    PidsEvents,
}

impl CgroupFileKind {
    fn from_name(name: &str) -> Option<Self> {
        match name {
            "cgroup.controllers" => Some(Self::Controllers),
            "cgroup.procs" => Some(Self::Procs),
            "cgroup.subtree_control" => Some(Self::SubtreeControl),
            "pids.max" => Some(Self::PidsMax),
            "pids.current" => Some(Self::PidsCurrent),
            "pids.peak" => Some(Self::PidsPeak),
            "pids.events" => Some(Self::PidsEvents),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Controllers => "cgroup.controllers",
            Self::Procs => "cgroup.procs",
            Self::SubtreeControl => "cgroup.subtree_control",
            Self::PidsMax => "pids.max",
            Self::PidsCurrent => "pids.current",
            Self::PidsPeak => "pids.peak",
            Self::PidsEvents => "pids.events",
        }
    }

    fn permission(self) -> NodePermission {
        let mode = match self {
            Self::Controllers | Self::PidsCurrent | Self::PidsPeak | Self::PidsEvents => 0o444,
            Self::Procs | Self::SubtreeControl | Self::PidsMax => 0o644,
        };
        NodePermission::from_bits_truncate(mode)
    }

    fn is_available(self, cgroup: &CgroupNode) -> bool {
        !matches!(
            self,
            Self::PidsMax | Self::PidsCurrent | Self::PidsPeak | Self::PidsEvents
        ) || cgroup.has_pids_interface()
    }
}

const CGROUP_FILES: [CgroupFileKind; 7] = [
    CgroupFileKind::Controllers,
    CgroupFileKind::Procs,
    CgroupFileKind::SubtreeControl,
    CgroupFileKind::PidsMax,
    CgroupFileKind::PidsCurrent,
    CgroupFileKind::PidsPeak,
    CgroupFileKind::PidsEvents,
];

#[derive(Clone, Copy)]
struct InodeAttributes {
    mode: NodePermission,
    uid: u32,
    gid: u32,
    atime: Duration,
    mtime: Duration,
}

impl InodeAttributes {
    fn new(mode: NodePermission, uid: u32, gid: u32) -> Self {
        Self {
            mode,
            uid,
            gid,
            atime: Duration::ZERO,
            mtime: Duration::ZERO,
        }
    }
}

struct CgroupInodes {
    directory: RawSpinLock<InodeAttributes>,
    files: [RawSpinLock<InodeAttributes>; CGROUP_FILES.len()],
}

impl CgroupInodes {
    fn new(mode: NodePermission, uid: u32, gid: u32) -> Arc<Self> {
        Arc::new(Self {
            directory: RawSpinLock::new(InodeAttributes::new(mode, uid, gid)),
            files: CGROUP_FILES
                .map(|kind| RawSpinLock::new(InodeAttributes::new(kind.permission(), uid, gid))),
        })
    }

    fn get(cgroup: &CgroupNode) -> Arc<Self> {
        cgroup.attachment(|| Self::new(NodePermission::from_bits_truncate(0o755), 0, 0))
    }

    fn for_node(&self, kind: Option<CgroupFileKind>) -> &RawSpinLock<InodeAttributes> {
        kind.map_or(&self.directory, |kind| &self.files[kind as usize])
    }
}

struct CgroupInode {
    inodes: Arc<CgroupInodes>,
    kind: Option<CgroupFileKind>,
    number: u64,
    cgroup: Arc<CgroupNode>,
}

impl CgroupInode {
    fn new(cgroup: &Arc<CgroupNode>, kind: Option<CgroupFileKind>) -> Self {
        Self {
            inodes: CgroupInodes::get(cgroup),
            kind,
            number: cgroup.id() * 8 + kind.map_or(0, |kind| kind as u64 + 1),
            cgroup: cgroup.clone(),
        }
    }

    fn metadata(&self, mut metadata: Metadata) -> Metadata {
        let attributes = *self.inodes.for_node(self.kind).lock_irqsave();
        metadata.inode = self.number;
        if !self.cgroup.is_online() {
            metadata.nlink = 0;
        }
        metadata.mode = attributes.mode;
        metadata.uid = attributes.uid;
        metadata.gid = attributes.gid;
        metadata.atime = attributes.atime;
        metadata.mtime = attributes.mtime;
        metadata
    }

    fn update(&self, update: MetadataUpdate) {
        let mut attributes = self.inodes.for_node(self.kind).lock_irqsave();
        if let Some(mode) = update.mode {
            attributes.mode = mode;
        }
        if let Some((uid, gid)) = update.owner {
            attributes.uid = uid;
            attributes.gid = gid;
        }
        if let Some(atime) = update.atime {
            attributes.atime = atime;
        }
        if let Some(mtime) = update.mtime {
            attributes.mtime = mtime;
        }
    }
}

fn authorize_migration(
    cred: &crate::task::Cred,
    source: &CgroupNode,
    destination: &CgroupNode,
) -> crate::StarryResult {
    let mut target_ancestors = alloc::collections::BTreeSet::new();
    target_ancestors.insert(destination.id());
    let mut next = destination.parent();
    while let Some(node) = next {
        target_ancestors.insert(node.id());
        next = node.parent();
    }
    let common = if target_ancestors.contains(&source.id()) {
        CgroupInodes::get(source)
    } else {
        let mut ancestor = source.parent();
        loop {
            let node = ancestor.ok_or(crate::StarryError::PermissionDenied)?;
            if target_ancestors.contains(&node.id()) {
                break CgroupInodes::get(&node);
            }
            ancestor = node.parent();
        }
    };

    check_procs_write(cred, &common)
}

pub(crate) fn authorize_clone(
    cred: &crate::task::Cred,
    source: &CgroupNode,
    destination: &CgroupNode,
) -> crate::StarryResult {
    check_procs_write(cred, &CgroupInodes::get(destination))?;
    authorize_migration(cred, source, destination)
}

fn check_procs_write(cred: &crate::task::Cred, inodes: &CgroupInodes) -> crate::StarryResult {
    let attrs = *inodes.for_node(Some(CgroupFileKind::Procs)).lock_irqsave();
    let write = if cred.fsuid == attrs.uid {
        NodePermission::OWNER_WRITE
    } else if cred.in_group(attrs.gid) {
        NodePermission::GROUP_WRITE
    } else {
        NodePermission::OTHER_WRITE
    };
    if attrs.mode.contains(write) || cred.has_cap_dac_override() {
        Ok(())
    } else {
        Err(crate::StarryError::PermissionDenied)
    }
}

fn control_file_error(error: crate::StarryError) -> VfsError {
    match error {
        // Removal can win after the initial online snapshot. Existing kernfs
        // control descriptions report ENODEV instead of path lookup's ENOENT.
        crate::StarryError::Cgroup(CgroupError::NotFound) => VfsError::NoSuchDevice,
        other => other.into(),
    }
}

struct CgroupFile {
    cgroup: Arc<CgroupNode>,
    kind: CgroupFileKind,
    // Registration has no opener; open descriptions retain immutable credentials.
    opener: Option<Arc<crate::task::Cred>>,
}

impl CgroupFile {
    fn read_content(&self) -> VfsResult<Vec<u8>> {
        if !self.cgroup.is_online() {
            return Err(VfsError::NoSuchDevice);
        }
        Ok(match self.kind {
            CgroupFileKind::Controllers => crate::cgroup::controllers_text(&self.cgroup)
                .as_bytes()
                .to_vec(),
            CgroupFileKind::Procs => {
                let current = crate::task::current_user_task();
                crate::cgroup::procs_text(&current, &self.cgroup).into_bytes()
            }
            CgroupFileKind::SubtreeControl => crate::cgroup::subtree_control_text(&self.cgroup)
                .as_bytes()
                .to_vec(),
            CgroupFileKind::PidsMax => crate::cgroup::pids_max_text(&self.cgroup)
                .map_err(control_file_error)?
                .into_bytes(),
            CgroupFileKind::PidsCurrent => crate::cgroup::pids_current_text(&self.cgroup)
                .map_err(control_file_error)?
                .into_bytes(),
            CgroupFileKind::PidsPeak => crate::cgroup::pids_peak_text(&self.cgroup)
                .map_err(control_file_error)?
                .into_bytes(),
            CgroupFileKind::PidsEvents => crate::cgroup::pids_events_text(&self.cgroup)
                .map_err(control_file_error)?
                .into_bytes(),
        })
    }
}

impl DirectRwFsFileOps for CgroupFile {
    fn open(&self, _access: OpenAccess) -> VfsResult<Option<Self>> {
        if !self.cgroup.is_online() {
            return Err(VfsError::NoSuchDevice);
        }
        if !matches!(self.kind, CgroupFileKind::Procs) {
            return Ok(None);
        }
        Ok(Some(Self {
            cgroup: self.cgroup.clone(),
            kind: self.kind,
            opener: Some(crate::task::current_user_task().as_thread().cred()),
        }))
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        let content = self.read_content()?;
        let offset = offset as usize;
        if offset >= content.len() {
            return Ok(0);
        }

        let content = &content[offset..];
        let read = content.len().min(buf.len());
        buf[..read].copy_from_slice(&content[..read]);
        Ok(read)
    }

    fn write_at(&self, buf: &[u8], _offset: u64) -> VfsResult<usize> {
        if !self.cgroup.is_online() {
            return Err(VfsError::NoSuchDevice);
        }
        let result = match self.kind {
            CgroupFileKind::Controllers => {
                return Err(VfsError::PermissionDenied);
            }
            CgroupFileKind::Procs => {
                let current = crate::task::current_user_task();
                let cred = self.opener.as_deref().ok_or(VfsError::BadFileDescriptor)?;
                crate::cgroup::write_procs(
                    &current,
                    self.cgroup.clone(),
                    buf,
                    |source, destination| authorize_migration(cred, source, destination),
                )
            }
            CgroupFileKind::SubtreeControl => {
                crate::cgroup::write_subtree_control(&self.cgroup, buf)
            }
            CgroupFileKind::PidsMax => crate::cgroup::write_pids_max(&self.cgroup, buf),
            CgroupFileKind::PidsCurrent | CgroupFileKind::PidsPeak | CgroupFileKind::PidsEvents => {
                return Err(VfsError::OperationNotPermitted);
            }
        };
        result.map_err(control_file_error)?;
        Ok(buf.len())
    }
}

struct CgroupControlFile {
    inode: CgroupInode,
    inner: Arc<SpecialFsFile<CgroupFile>>,
}

#[inherit_methods(from = "self.inner")]
impl NodeOps for CgroupControlFile {
    fn inode(&self) -> u64 {
        self.inode.number
    }

    fn metadata(&self) -> VfsResult<Metadata> {
        Ok(self.inode.metadata(self.inner.metadata()?))
    }

    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()> {
        self.inode.update(update);
        Ok(())
    }

    fn filesystem(&self) -> &dyn FilesystemOps;
    fn sync(&self, data_only: bool) -> VfsResult<()>;
    fn flags(&self) -> NodeFlags;

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

#[inherit_methods(from = "self.inner")]
impl RegularFileOps for CgroupControlFile {
    fn open(&self, access: OpenAccess) -> VfsResult<Option<FileNode>>;
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize>;
    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize>;
    fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)>;
    fn set_len(&self, len: u64) -> VfsResult<()>;
}

struct CgroupDir {
    inode: CgroupInode,
    node: SimpleFsNode,
    this: WeakDirEntry,
    fs: Arc<SimpleFs>,
    cgroup: Arc<CgroupNode>,
}

impl CgroupDir {
    fn new(fs: Arc<SimpleFs>, cgroup: Arc<CgroupNode>, this: WeakDirEntry) -> Arc<Self> {
        Arc::new(Self {
            inode: CgroupInode::new(&cgroup, None),
            node: SimpleFsNode::new(
                fs.clone(),
                NodeType::Directory,
                NodePermission::from_bits_truncate(0o755),
            ),
            this,
            fs,
            cgroup,
        })
    }

    fn new_maker(fs: Arc<SimpleFs>, cgroup: Arc<CgroupNode>) -> DirMaker {
        Arc::new(move |this| Self::new(fs.clone(), cgroup.clone(), this))
    }

    fn this_entry(&self) -> VfsResult<DirEntry> {
        self.this.upgrade().ok_or(VfsError::NotFound)
    }

    fn file_entry(&self, kind: CgroupFileKind) -> VfsResult<DirEntry> {
        if !kind.is_available(&self.cgroup) {
            return Err(VfsError::NotFound);
        }
        let file = SpecialFsFile::new_regular_with_perm(
            self.fs.clone(),
            CgroupFile {
                cgroup: self.cgroup.clone(),
                kind,
                opener: None,
            },
            kind.permission(),
        );
        let reference = Reference::new(self.this.upgrade(), kind.name().to_string());
        Ok(DirEntry::new_file(
            FileNode::new(Arc::new(CgroupControlFile {
                inode: CgroupInode::new(&self.cgroup, Some(kind)),
                inner: file,
            })),
            reference,
        ))
    }

    fn child_dir_entry(&self, name: &str, cgroup: Arc<CgroupNode>) -> DirEntry {
        let maker = Self::new_maker(self.fs.clone(), cgroup);
        let reference = Reference::new(self.this.upgrade(), name.to_string());
        DirEntry::new_dir(|this| DirNode::new(maker(this)), reference)
    }
}

#[inherit_methods(from = "self.node")]
impl NodeOps for CgroupDir {
    fn inode(&self) -> u64 {
        self.inode.number
    }

    fn metadata(&self) -> VfsResult<Metadata> {
        Ok(self.inode.metadata(self.node.metadata()?))
    }

    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()> {
        self.inode.update(update);
        Ok(())
    }

    fn filesystem(&self) -> &dyn FilesystemOps;

    fn sync(&self, data_only: bool) -> VfsResult<()>;

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

impl DirNodeOps for CgroupDir {
    fn read_dir(&self, cursor: DirectoryCursor, sink: &mut dyn DirEntrySink) -> VfsResult<usize> {
        if !self.cgroup.is_online() {
            return Err(VfsError::NotFound);
        }
        let mut names = Vec::new();
        names.push(DOT.to_string());
        names.push(DOTDOT.to_string());
        for kind in CGROUP_FILES {
            if kind.is_available(&self.cgroup) {
                names.push(kind.name().to_string());
            }
        }
        names.extend(self.cgroup.child_names());

        let this_entry = self.this_entry()?;
        let this_dir = this_entry.as_dir()?;
        let mut count = 0;
        for (i, name) in names.iter().enumerate().skip(cursor.offset() as usize) {
            let metadata = match name.as_str() {
                DOT => this_entry.metadata(),
                DOTDOT => this_entry
                    .parent()
                    .map_or_else(|| this_entry.metadata(), |parent| parent.metadata()),
                other => this_dir.lookup(other)?.metadata(),
            }?;
            if !sink.accept(
                name.as_bytes(),
                metadata.inode,
                metadata.node_type,
                DirectoryCursor::new(i as u64 + 1),
            ) {
                break;
            }
            count += 1;
        }
        Ok(count)
    }

    fn lookup(&self, name: axfs_ng_vfs::path::ValidatedName<'_>) -> VfsResult<DirEntry> {
        if !self.cgroup.is_online() {
            return Err(VfsError::NotFound);
        }
        let name = name.as_str();
        if let Some(kind) = CgroupFileKind::from_name(name) {
            return self.file_entry(kind);
        }

        let child = self
            .cgroup
            .lookup_child(name)
            .map_err(cgroup_error_to_vfs_error)?;
        Ok(self.child_dir_entry(name, child))
    }

    fn is_cacheable(&self) -> bool {
        false
    }

    fn has_children(&self) -> VfsResult<bool> {
        Ok(!self.cgroup.child_names().is_empty())
    }

    fn nonempty_rmdir_error(&self) -> VfsError {
        VfsError::ResourceBusy
    }

    fn mut_ops(&self) -> VfsResult<&dyn DirMutOps> {
        Ok(self)
    }
}

impl DirMutOps for CgroupDir {
    fn create(
        &self,
        name: axfs_ng_vfs::path::ValidatedName<'_>,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> VfsResult<DirEntry> {
        let name = name.as_str();
        if crate::cgroup::is_interface_file_name(name) {
            return Err(VfsError::AlreadyExists);
        }
        if spec != CreateSpec::Directory {
            return Err(VfsError::OperationNotPermitted);
        }

        let child = self
            .cgroup
            .create_child_with_attachment(
                name,
                CgroupInodes::new(attr.permission, attr.uid, attr.gid),
            )
            .map_err(cgroup_error_to_vfs_error)?;
        Ok(self.child_dir_entry(name, child))
    }

    fn link(&self, _name: &str, _node: &DirEntry) -> VfsResult<DirEntry> {
        Err(VfsError::OperationNotPermitted)
    }

    fn unlink(&self, name: &str, _is_dir: bool) -> VfsResult<()> {
        if crate::cgroup::is_interface_file_name(name) {
            return Err(VfsError::OperationNotPermitted);
        }
        self.cgroup
            .remove_child(name)
            .map_err(cgroup_error_to_vfs_error)
    }

    fn rename(
        &self,
        _src_name: &str,
        _dst_dir: &DirNode,
        _dst_name: &str,
        _options: RenameOptions,
    ) -> VfsResult<()> {
        Err(VfsError::OperationNotPermitted)
    }
}

fn cgroup_error_to_vfs_error(error: CgroupError) -> VfsError {
    match error {
        CgroupError::NotInitialized | CgroupError::InvalidInput => VfsError::InvalidInput,
        CgroupError::NotFound => VfsError::NotFound,
        CgroupError::AlreadyExists => VfsError::AlreadyExists,
        CgroupError::ResourceBusy => VfsError::ResourceBusy,
        CgroupError::LimitExceeded => VfsError::WouldBlock,
        CgroupError::NoSuchProcess => VfsError::NotFound,
        CgroupError::DirectoryNotEmpty => VfsError::DirectoryNotEmpty,
    }
}

/// Creates a new cgroup2 mount from a retained, still-online namespace root.
pub(crate) fn new_cgroup2fs(root: Arc<CgroupNode>) -> VfsResult<Filesystem> {
    if !root.is_online() {
        return Err(VfsError::NotFound);
    }
    Ok(SimpleFs::new_with(
        ax_fs_ng::filesystem_domain(),
        "cgroup2".into(),
        CGROUP2_SUPER_MAGIC,
        move |fs| CgroupDir::new_maker(fs, root),
    ))
}

/// Return the cgroup node represented by an open cgroup2 directory.
pub(crate) fn node_from_location(location: &Location) -> Option<Arc<CgroupNode>> {
    location
        .entry()
        .downcast::<CgroupDir>()
        .ok()
        .map(|directory| directory.cgroup.clone())
}
