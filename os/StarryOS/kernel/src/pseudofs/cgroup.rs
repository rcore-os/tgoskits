use alloc::{
    borrow::Cow,
    boxed::Box,
    collections::BTreeMap,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{any::Any, fmt};

use ax_cgroup::{CgroupError, CgroupNode, CgroupPin};
use ax_lazyinit::OnceLock;
use axfs_ng_vfs::{
    CreateAttr, CreateSpec, DirEntry, DirEntrySink, DirMutOps, DirNode, DirNodeOps,
    DirectoryCursor, DirectoryReadState, FileNode, Filesystem, FilesystemMountLease, FilesystemOps,
    Location, Metadata, MetadataUpdate, NodeOps, NodePermission, NodeType, RenameOptions, VfsError,
    VfsResult, WeakDirEntry,
};
use inherit_methods_macro::inherit_methods;

use super::{
    DirMaker, DirectRwFsFileOps, SimpleFs, SimpleFsNode, SpecialFsFile,
    static_dir::{FIRST_CHILD, child_reference, read_entries},
};
use crate::sync::Mutex;

const CGROUP2_SUPER_MAGIC: u32 = 0x6367_7270;

#[derive(Clone, Copy)]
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

struct CgroupFile {
    cgroup: Weak<CgroupNode>,
    kind: CgroupFileKind,
}

impl CgroupFile {
    fn read_content(&self) -> VfsResult<Vec<u8>> {
        let cgroup = self.cgroup.upgrade().ok_or(VfsError::NotFound)?;
        Ok(match self.kind {
            CgroupFileKind::Controllers => {
                crate::cgroup::controllers_text(&cgroup).as_bytes().to_vec()
            }
            CgroupFileKind::Procs => {
                let current = crate::task::current_user_task();
                crate::cgroup::procs_text(&current, &cgroup).into_bytes()
            }
            CgroupFileKind::SubtreeControl => crate::cgroup::subtree_control_text(&cgroup)
                .as_bytes()
                .to_vec(),
            CgroupFileKind::PidsMax => crate::cgroup::pids_max_text(&cgroup)?.into_bytes(),
            CgroupFileKind::PidsCurrent => crate::cgroup::pids_current_text(&cgroup)?.into_bytes(),
            CgroupFileKind::PidsPeak => crate::cgroup::pids_peak_text(&cgroup)?.into_bytes(),
            CgroupFileKind::PidsEvents => crate::cgroup::pids_events_text(&cgroup)?.into_bytes(),
        })
    }
}

impl DirectRwFsFileOps for CgroupFile {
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
        let cgroup = self.cgroup.upgrade().ok_or(VfsError::NotFound)?;
        match self.kind {
            CgroupFileKind::Controllers => {
                return Err(VfsError::PermissionDenied);
            }
            CgroupFileKind::Procs => {
                let current = crate::task::current_user_task();
                crate::cgroup::write_procs(&current, cgroup, buf)?
            }
            CgroupFileKind::SubtreeControl => crate::cgroup::write_subtree_control(&cgroup, buf)?,
            CgroupFileKind::PidsMax => crate::cgroup::write_pids_max(&cgroup, buf)?,
            CgroupFileKind::PidsCurrent | CgroupFileKind::PidsPeak | CgroupFileKind::PidsEvents => {
                return Err(VfsError::OperationNotPermitted);
            }
        }
        Ok(buf.len())
    }
}

struct CgroupInode {
    identity: Weak<CgroupNode>,
    node: Arc<SimpleFsNode>,
    controls: [OnceLock<Arc<SpecialFsFile<CgroupFile>>>; CGROUP_FILES.len()],
}

/// The superblock owns inode allocations, not dentries. Another proc namespace
/// view may mutate the same hierarchy, so child names stay uncached.
#[derive(Default)]
struct CgroupInodes(Mutex<BTreeMap<u64, Arc<CgroupInode>>>);

impl CgroupInodes {
    fn get(&self, fs: &Arc<SimpleFs>, group: &Arc<CgroupNode>) -> Arc<CgroupInode> {
        let mut inodes = self.0.lock();
        if let Some(inode) = inodes.get(&group.id()) {
            return inode.clone();
        }
        inodes.retain(|_, inode| inode.identity.strong_count() != 0);
        let inode = Arc::new(CgroupInode {
            identity: Arc::downgrade(group),
            node: Arc::new(SimpleFsNode::new(
                fs.clone(),
                NodeType::Directory,
                NodePermission::from_bits_truncate(0o755),
            )),
            controls: [const { OnceLock::new() }; CGROUP_FILES.len()],
        });
        inodes.insert(group.id(), inode.clone());
        inode
    }
}

struct CgroupDir {
    node: Arc<SimpleFsNode>,
    this: WeakDirEntry,
    fs: Arc<SimpleFs>,
    inodes: Arc<CgroupInodes>,
    inode: Arc<CgroupInode>,
    cgroup: Arc<CgroupNode>,
}

impl CgroupDir {
    fn new_maker(
        fs: Arc<SimpleFs>,
        cgroup: Arc<CgroupNode>,
        inodes: Arc<CgroupInodes>,
    ) -> DirMaker {
        let inode = inodes.get(&fs, &cgroup);
        Arc::new(move |this| {
            Arc::new(Self {
                node: inode.node.clone(),
                this,
                fs: fs.clone(),
                inodes: inodes.clone(),
                inode: inode.clone(),
                cgroup: cgroup.clone(),
            })
        })
    }

    fn file_entry(&self, kind: CgroupFileKind) -> VfsResult<DirEntry> {
        let reference = child_reference(&self.this, kind.name())?;
        if !kind.is_available(&self.cgroup) {
            return Err(VfsError::NotFound);
        }
        let file = self.inode.controls[kind as usize].get_or_try_init(|| {
            Ok::<_, VfsError>(SpecialFsFile::new_regular_with_perm(
                self.fs.clone(),
                CgroupFile {
                    cgroup: Arc::downgrade(&self.cgroup),
                    kind,
                },
                kind.permission(),
            ))
        })?;
        Ok(DirEntry::new_file(FileNode::new(file.clone()), reference))
    }

    fn child_dir_entry(&self, name: &str, cgroup: Arc<CgroupNode>) -> VfsResult<DirEntry> {
        let reference = child_reference(&self.this, name)?;
        let maker = Self::new_maker(self.fs.clone(), cgroup, self.inodes.clone());
        Ok(DirEntry::new_dir(
            |this| DirNode::new(maker(this)),
            reference,
        ))
    }

    fn cookies(&self) -> Vec<(u64, Cow<'static, str>)> {
        let mut names: Vec<_> = CGROUP_FILES
            .iter()
            .enumerate()
            .filter(|(_, kind)| kind.is_available(&self.cgroup))
            .map(|(index, kind)| (FIRST_CHILD + index as u64, Cow::Borrowed(kind.name())))
            .collect();
        let base = FIRST_CHILD + CGROUP_FILES.len() as u64;
        let mut children: Vec<_> = self
            .cgroup
            .child_names()
            .into_iter()
            .filter_map(|name| {
                let child = self.cgroup.lookup_child(&name).ok()?;
                Some((base + child.id(), Cow::Owned(name)))
            })
            .collect();
        children.sort_unstable_by_key(|(cookie, _)| *cookie);
        names.extend(children);
        names
    }
}

#[inherit_methods(from = "self.node")]
impl NodeOps for CgroupDir {
    fn inode(&self) -> u64;

    fn metadata(&self) -> VfsResult<Metadata>;

    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()>;

    fn filesystem(&self) -> &dyn FilesystemOps;

    fn sync(&self, data_only: bool) -> VfsResult<()>;

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

impl DirNodeOps for CgroupDir {
    fn read_dir(&self, cursor: DirectoryCursor, sink: &mut dyn DirEntrySink) -> VfsResult<usize> {
        read_entries(&self.this, self.cookies().into_iter(), cursor, sink)
    }

    fn open_directory_read_state(&self) -> VfsResult<Box<dyn DirectoryReadState>> {
        Ok(Box::new(()))
    }

    fn read_dir_with_state(
        &self,
        _state: &mut dyn DirectoryReadState,
        cursor: DirectoryCursor,
        sink: &mut dyn DirEntrySink,
    ) -> VfsResult<usize> {
        self.read_dir(cursor, sink)
    }

    fn directory_end_cursor(&self) -> VfsResult<DirectoryCursor> {
        Ok(DirectoryCursor::new(
            self.cookies()
                .last()
                .map_or(FIRST_CHILD, |(cookie, _)| cookie + 1),
        ))
    }

    fn lookup(&self, name: axfs_ng_vfs::path::ValidatedName<'_>) -> VfsResult<DirEntry> {
        let name = name.as_str();
        if let Some(kind) = CgroupFileKind::from_name(name) {
            return self.file_entry(kind);
        }

        let child = self
            .cgroup
            .lookup_child(name)
            .map_err(cgroup_error_to_vfs_error)?;
        self.child_dir_entry(name, child)
    }

    fn is_cacheable(&self) -> bool {
        false
    }

    fn has_children(&self) -> VfsResult<bool> {
        Ok(!self.cgroup.child_names().is_empty())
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
        _attr: CreateAttr,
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
            .create_child(name)
            .map_err(cgroup_error_to_vfs_error)?;
        self.child_dir_entry(name, child)
    }

    fn link(&self, _name: &str, _node: &DirEntry) -> VfsResult<DirEntry> {
        Err(VfsError::OperationNotPermitted)
    }

    fn unlink(&self, name: &str, is_dir: bool) -> VfsResult<()> {
        if let Some(kind) = CgroupFileKind::from_name(name) {
            if !kind.is_available(&self.cgroup) {
                return Err(VfsError::NotFound);
            }
            return Err(if is_dir {
                VfsError::NotADirectory
            } else {
                VfsError::OperationNotPermitted
            });
        }
        if !is_dir {
            self.cgroup
                .lookup_child(name)
                .map_err(cgroup_error_to_vfs_error)?;
            return Err(VfsError::IsADirectory);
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

/// Create a cgroup2 filesystem rooted at a stable namespace snapshot.
pub(crate) fn new_cgroup2fs(pin: CgroupPin) -> Filesystem {
    let root = pin.node();
    SimpleFs::new_with_mount_lease(
        ax_fs_ng::filesystem_domain(),
        "cgroup2".into(),
        CGROUP2_SUPER_MAGIC,
        Some(Arc::new(CgroupRootLease(pin))),
        move |fs| CgroupDir::new_maker(fs, root, Arc::new(CgroupInodes::default())),
    )
}

struct CgroupRootLease(CgroupPin);

impl fmt::Debug for CgroupRootLease {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("CgroupRootLease")
            .field(&self.0.node().id())
            .finish()
    }
}

impl FilesystemMountLease for CgroupRootLease {}

/// Return the cgroup node represented by an open cgroup2 directory.
pub(crate) fn node_from_location(location: &Location) -> Option<Arc<CgroupNode>> {
    location
        .entry()
        .downcast::<CgroupDir>()
        .ok()
        .map(|directory| directory.cgroup.clone())
}
