use alloc::{string::ToString, sync::Arc, vec::Vec};
use core::{
    any::Any,
    fmt,
    sync::atomic::{AtomicBool, Ordering},
};

use ax_cgroup::{CgroupError, CgroupNode, CgroupPin};
use ax_fs_ng::vfs::{FileFlags, OpenedFileIo};
use axfs_ng_vfs::{
    CreateAttr, CreateSpec, DirEntry, DirEntrySink, DirMutOps, DirNode, DirNodeOps,
    DirectoryCursor, FileNode, Filesystem, FilesystemMountLease, FilesystemOps, Location, Metadata,
    MetadataUpdate, NodeFlags, NodeOps, NodePermission, NodeType, Reference, RenameOptions,
    VfsError, VfsResult, WeakDirEntry,
    path::{DOT, DOTDOT},
};
use inherit_methods_macro::inherit_methods;

use super::{DirMaker, DirectRwFsFileOps, SimpleFs, SimpleFsNode, SpecialFsFile};
use crate::{namespace::ROOT_CGROUP_NS, task::UserTaskRef};

const CGROUP2_SUPER_MAGIC: u32 = 0x6367_7270;

// Every cgroup2 view in this kernel uses the same ax_cgroup hierarchy.
static NSDELEGATE: AtomicBool = AtomicBool::new(false);

// Absence means this filesystem was not created from the initial namespaces;
// a present false value explicitly clears the shared option.
struct PendingNsdelegate(bool);

pub(crate) fn activate_mount_policy(current: &UserTaskRef, filesystem: &Filesystem) {
    if let Some(options) = filesystem.root_dir().user_data().get::<PendingNsdelegate>() {
        replace_mount_policy(current, options.0);
    }
}

/// Commit the options of a successful legacy superblock remount.
pub(crate) fn reconfigure_mount_policy(current: &UserTaskRef, target: &Location, nsdelegate: bool) {
    let Some(node) = node_from_location(target) else {
        return;
    };
    if !Arc::ptr_eq(&node, &ax_cgroup::root()) {
        return;
    }
    replace_mount_policy(current, nsdelegate);
}

fn replace_mount_policy(current: &UserTaskRef, nsdelegate: bool) {
    let thread = current.as_thread();
    let namespaces = thread.proc_data.namespace_snapshot();
    // The kernel does not scope capability bits to user namespaces yet.
    if namespaces.in_initial_user_ns()
        && Arc::ptr_eq(&namespaces.cgroup_ns, &ROOT_CGROUP_NS)
        && thread.cred().has_cap_sys_admin()
    {
        NSDELEGATE.store(nsdelegate, Ordering::Release);
    }
}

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

    fn is_parent_control(self) -> bool {
        match self {
            Self::PidsMax => true,
            // The two writable core delegation interfaces keep their own
            // checks. The remaining files are already read-only.
            Self::Procs
            | Self::SubtreeControl
            | Self::Controllers
            | Self::PidsCurrent
            | Self::PidsPeak
            | Self::PidsEvents => false,
        }
    }

    fn needs_opener(self) -> bool {
        matches!(self, Self::Procs) || self.is_parent_control()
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

#[derive(Clone)]
struct CgroupFile {
    cgroup: Arc<CgroupNode>,
    kind: CgroupFileKind,
}

impl CgroupFile {
    fn read_content(&self) -> VfsResult<Vec<u8>> {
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
            CgroupFileKind::PidsMax => crate::cgroup::pids_max_text(&self.cgroup)?.into_bytes(),
            CgroupFileKind::PidsCurrent => {
                crate::cgroup::pids_current_text(&self.cgroup)?.into_bytes()
            }
            CgroupFileKind::PidsPeak => crate::cgroup::pids_peak_text(&self.cgroup)?.into_bytes(),
            CgroupFileKind::PidsEvents => {
                crate::cgroup::pids_events_text(&self.cgroup)?.into_bytes()
            }
        })
    }
    fn write_content(
        &self,
        buf: &[u8],
        delegation_root: Option<&CgroupNode>,
    ) -> VfsResult<usize> {
        match self.kind {
            CgroupFileKind::Controllers => {
                return Err(VfsError::PermissionDenied);
            }
            CgroupFileKind::Procs => {
                let current = crate::task::current_user_task();
                crate::cgroup::write_procs(&current, self.cgroup.clone(), buf, delegation_root)?
            }
            CgroupFileKind::SubtreeControl => {
                crate::cgroup::write_subtree_control(&self.cgroup, buf)?
            }
            CgroupFileKind::PidsMax => crate::cgroup::write_pids_max(&self.cgroup, buf)?,
            CgroupFileKind::PidsCurrent | CgroupFileKind::PidsPeak | CgroupFileKind::PidsEvents => {
                return Err(VfsError::OperationNotPermitted);
            }
        }
        Ok(buf.len())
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
        if self.kind.needs_opener() && NSDELEGATE.load(Ordering::Acquire) {
            // A backend without per-open context cannot establish delegation
            // authority (for example, through a stacked filesystem).
            return Err(VfsError::OperationNotPermitted);
        }
        self.write_content(buf, None)
    }
}

struct OpenedCgroupControl {
    location: Location,
    control: Arc<CgroupFile>,
    at_delegated_root: bool,
    procs_root: Option<Arc<CgroupNode>>,
}

impl OpenedFileIo for OpenedCgroupControl {
    fn len(&self) -> VfsResult<u64> {
        self.location.len()
    }

    fn flags(&self) -> NodeFlags {
        self.location.flags()
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        self.control.read_at(buf, offset)
    }

    fn write_at(&self, buf: &[u8], _offset: u64) -> VfsResult<usize> {
        let delegation_root = if NSDELEGATE.load(Ordering::Acquire) {
            if self.at_delegated_root {
                return Err(VfsError::OperationNotPermitted);
            }
            self.procs_root.as_deref()
        } else {
            None
        };
        self.control.write_content(buf, delegation_root)
    }

    fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
        Ok((self.write_at(buf, 0)?, 0))
    }

    fn set_len(&self, len: u64) -> VfsResult<()> {
        self.location.entry().as_file()?.set_len(len)
    }

    fn sync(&self, data_only: bool) -> VfsResult<()> {
        OpenedFileIo::sync(&self.location, data_only)
    }
}

pub(crate) fn bind_opened_control(current: &UserTaskRef, file: ax_fs_ng::File) -> ax_fs_ng::File {
    if !file.flags().contains(FileFlags::WRITE) {
        return file;
    }
    let Some(control) = file.location().user_data().get::<CgroupFile>() else {
        return file;
    };
    let snapshot = current.as_thread().proc_data.namespace_snapshot();
    let (at_delegated_root, procs_root) =
        if Arc::ptr_eq(&snapshot.cgroup_ns, &ROOT_CGROUP_NS) {
            (false, None)
        } else {
            let namespace = snapshot.cgroup_ns.lock_irqsave();
            if matches!(control.kind, CgroupFileKind::Procs) {
                // Keep the opener's root identity even if policy is enabled
                // later, without adding a mount or namespace removal pin.
                (false, Some(namespace.root()))
            } else {
                (Arc::ptr_eq(&namespace.root(), &control.cgroup), None)
            }
        };
    let location = file.location().clone();
    file.bind_opened_io(Arc::new(OpenedCgroupControl {
        location,
        control,
        at_delegated_root,
        procs_root,
    }))
}

struct CgroupDir {
    node: SimpleFsNode,
    this: WeakDirEntry,
    fs: Arc<SimpleFs>,
    cgroup: Arc<CgroupNode>,
}

impl CgroupDir {
    fn new(fs: Arc<SimpleFs>, cgroup: Arc<CgroupNode>, this: WeakDirEntry) -> Arc<Self> {
        Arc::new(Self {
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
        let control = CgroupFile {
            cgroup: self.cgroup.clone(),
            kind,
        };
        let file = SpecialFsFile::new_regular_with_perm(
            self.fs.clone(),
            control.clone(),
            kind.permission(),
        );
        let reference = Reference::new(self.this.upgrade(), kind.name().to_string());
        let entry = DirEntry::new_file(FileNode::new(file), reference);
        if kind.needs_opener() {
            entry.user_data().insert(control);
        }
        Ok(entry)
    }

    fn child_dir_entry(&self, name: &str, cgroup: Arc<CgroupNode>) -> DirEntry {
        let maker = Self::new_maker(self.fs.clone(), cgroup);
        let reference = Reference::new(self.this.upgrade(), name.to_string());
        DirEntry::new_dir(|this| DirNode::new(maker(this)), reference)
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

/// Create a cgroup2 filesystem rooted at a stable namespace snapshot.
pub(crate) fn new_cgroup2fs(pin: CgroupPin, nsdelegate: Option<bool>) -> Filesystem {
    let root = pin.node();
    let filesystem = SimpleFs::new_with_mount_lease(
        ax_fs_ng::filesystem_domain(),
        "cgroup2".into(),
        CGROUP2_SUPER_MAGIC,
        Some(Arc::new(CgroupRootLease(pin))),
        move |fs| CgroupDir::new_maker(fs, root),
    );
    if let Some(nsdelegate) = nsdelegate {
        filesystem
            .root_dir()
            .user_data()
            .insert(PendingNsdelegate(nsdelegate));
    }
    filesystem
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
