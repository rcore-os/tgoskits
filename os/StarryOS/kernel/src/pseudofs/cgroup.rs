use alloc::{
    borrow::Cow,
    boxed::Box,
    collections::BTreeMap,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    any::Any,
    fmt,
    sync::atomic::{AtomicBool, Ordering},
};

use ax_cgroup::{CgroupError, CgroupNode, CgroupPin};
use ax_fs_ng::vfs::{FileFlags, OpenedFileIo};
use ax_lazyinit::OnceLock;
use axfs_ng_vfs::{
    CanonicalSlot, CreateAttr, CreateSpec, DirEntry, DirEntrySink, DirNode, DirNodeOps,
    DirectoryCursor, DirectoryReadState, FileNode, Filesystem, FilesystemMountLease, FilesystemOps,
    InstallEffect, Location, Metadata, MetadataUpdate, NameKey, NamespaceAccess,
    NamespaceDirMutOps, NamespaceLookupPolicy, NamespaceOutcome, NamespaceWrite, NodeFlags,
    NodeOps, NodePermission, NodeType, Reference, RegularFileOps, RemoveEffect, RenameEffect,
    RenameOptions, SlotAfter, VfsError, VfsResult, WeakDirEntry,
};
use inherit_methods_macro::inherit_methods;

use super::{
    DirMaker, DirectRwFsFileOps, SimpleFs, SimpleFsNode, SpecialFsFile,
    static_dir::{FIRST_CHILD, child_reference, read_entries},
};
use crate::{
    namespace::ROOT_CGROUP_NS,
    sync::Mutex,
    task::{Cred, UserTaskRef},
};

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
    if thread.cred().in_initial_user_namespace()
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

    fn is_procs(self) -> bool {
        matches!(self, Self::Procs)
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
        self.is_procs() || self.is_parent_control()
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
    cgroup: Arc<CgroupNode>,
    kind: CgroupFileKind,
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
    fn write_content(&self, buf: &[u8]) -> VfsResult<usize> {
        if !self.cgroup.is_online() {
            return Err(VfsError::NoSuchDevice);
        }
        match self.kind {
            CgroupFileKind::Controllers => {
                return Err(VfsError::PermissionDenied);
            }
            CgroupFileKind::Procs => {
                // A direct/backend write does not carry the VFS open authority.
                return Err(VfsError::OperationNotPermitted);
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
        if self.kind.is_parent_control() && NSDELEGATE.load(Ordering::Acquire) {
            // A backend without per-open context cannot establish delegation
            // authority (for example, through a stacked filesystem).
            return Err(VfsError::OperationNotPermitted);
        }
        self.write_content(buf)
    }
}

/// Per-view inode identity with DAC metadata owned by the stable cgroup node.
struct CgroupProcsInode {
    file: Arc<SpecialFsFile<CachedCgroupFile>>,
    cgroup: Weak<CgroupNode>,
}

#[inherit_methods(from = "self.file")]
impl NodeOps for CgroupProcsInode {
    fn inode(&self) -> u64;
    fn filesystem(&self) -> &dyn FilesystemOps;
    fn sync(&self, data_only: bool) -> VfsResult<()>;
    fn len(&self) -> VfsResult<u64>;
    fn flags(&self) -> NodeFlags;
    fn shared_inode_lock(&self) -> Option<axfs_ng_vfs::InodeLock>;

    fn metadata(&self) -> VfsResult<Metadata> {
        let mut metadata = self.file.metadata()?;
        let cgroup = self.cgroup.upgrade().ok_or(VfsError::NotFound)?;
        let permissions = cgroup.procs_permissions();
        metadata.uid = permissions.uid;
        metadata.gid = permissions.gid;
        metadata.mode = NodePermission::from_bits_truncate(permissions.mode);
        Ok(metadata)
    }

    fn update_metadata(&self, mut update: MetadataUpdate) -> VfsResult<()> {
        let cgroup = self.cgroup.upgrade().ok_or(VfsError::NotFound)?;
        let mode = update.mode.take().map(|mode| mode.bits());
        let owner = update.owner.take();
        self.file.update_metadata(update)?;
        if mode.is_some() || owner.is_some() {
            cgroup.update_procs_permissions(mode, owner);
        }
        Ok(())
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

#[inherit_methods(from = "self.file")]
impl RegularFileOps for CgroupProcsInode {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize>;
    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize>;
    fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)>;
    fn set_len(&self, len: u64) -> VfsResult<()>;
}

struct ProcsOpenAuthority {
    cred: Arc<Cred>,
    // Keep the opened scope without creating a mount or namespace removal pin.
    root: Option<Arc<CgroupNode>>,
}

pub(crate) fn clone_scope(task: &UserTaskRef) -> Option<Arc<CgroupNode>> {
    delegated_root(task).filter(|_| NSDELEGATE.load(Ordering::Acquire))
}

fn delegated_root(task: &UserTaskRef) -> Option<Arc<CgroupNode>> {
    let snapshot = task.as_thread().proc_data.namespace_snapshot();
    if Arc::ptr_eq(&snapshot.cgroup_ns, &ROOT_CGROUP_NS) {
        None
    } else {
        Some(snapshot.cgroup_ns.lock_irqsave().root())
    }
}

struct OpenedCgroupControl {
    location: Location,
    control: Arc<CgroupFile>,
    at_delegated_root: bool,
    procs: Option<ProcsOpenAuthority>,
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
        if !self.control.cgroup.is_online() {
            return Err(VfsError::NoSuchDevice);
        }
        let nsdelegate = NSDELEGATE.load(Ordering::Acquire);
        if let Some(opener) = &self.procs {
            let writer = crate::task::current_user_task();
            // The opened file carries cgroup authority. The current task is
            // still needed to resolve the PID in the writer's PID namespace.
            let root = opener.root.as_deref().filter(|_| nsdelegate);
            crate::cgroup::write_procs(
                &writer,
                self.control.cgroup.clone(),
                buf,
                root.as_slice(),
                &opener.cred,
            )?;
            return Ok(buf.len());
        }
        if nsdelegate && self.at_delegated_root {
            return Err(VfsError::OperationNotPermitted);
        }
        self.control.write_content(buf)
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

pub(crate) fn bind_opened_control(
    current: &UserTaskRef,
    file: ax_fs_ng::File,
    cred: &Arc<Cred>,
) -> ax_fs_ng::File {
    if !file.flags().contains(FileFlags::WRITE) {
        return file;
    }
    let Some(control) = file.location().user_data().get::<CgroupFile>() else {
        return file;
    };
    let root = delegated_root(current);
    let at_delegated_root = !control.kind.is_procs()
        && root
            .as_ref()
            .is_some_and(|root| Arc::ptr_eq(root, &control.cgroup));
    let procs = control.kind.is_procs().then(|| ProcsOpenAuthority {
        cred: cred.clone(),
        root,
    });
    let location = file.location().clone();
    file.bind_opened_io(Arc::new(OpenedCgroupControl {
        location,
        control,
        at_delegated_root,
        procs,
    }))
}

// Cached inodes must not keep a removed group alive. A control dentry
// carrying per-open authority retains its target independently.
struct CachedCgroupFile {
    cgroup: Weak<CgroupNode>,
    kind: CgroupFileKind,
}

impl CachedCgroupFile {
    fn control(&self) -> VfsResult<CgroupFile> {
        Ok(CgroupFile {
            cgroup: self.cgroup.upgrade().ok_or(VfsError::NotFound)?,
            kind: self.kind,
        })
    }
}

impl DirectRwFsFileOps for CachedCgroupFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        self.control()?.read_at(buf, offset)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        self.control()?.write_at(buf, offset)
    }
}

struct CgroupInode {
    identity: Weak<CgroupNode>,
    node: Arc<SimpleFsNode>,
    controls: [OnceLock<FileNode>; CGROUP_FILES.len()],
}

/// The superblock owns inode allocations, not dentries. Independently
/// mounted views share the native hierarchy, so VFS name hits are revalidated.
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
            let cgroup = Arc::downgrade(&self.cgroup);
            let file = SpecialFsFile::new_regular_with_perm(
                self.fs.clone(),
                CachedCgroupFile {
                    cgroup: cgroup.clone(),
                    kind,
                },
                kind.permission(),
            );
            Ok::<_, VfsError>(if kind.is_procs() {
                FileNode::new(Arc::new(CgroupProcsInode { file, cgroup }))
            } else {
                FileNode::new(file)
            })
        })?;
        let entry = DirEntry::new_file(file.clone(), reference);
        if kind.needs_opener() {
            let control = CgroupFile {
                cgroup: self.cgroup.clone(),
                kind,
            };
            entry.user_data().insert(control);
        }
        Ok(entry)
    }

    fn child_dir_entry(&self, reference: Reference, cgroup: Arc<CgroupNode>) -> DirEntry {
        let maker = Self::new_maker(self.fs.clone(), cgroup, self.inodes.clone());
        DirEntry::new_dir(|this| DirNode::new(maker(this)), reference)
    }

    fn lookup_binding(&self, name: &str) -> VfsResult<DirEntry> {
        if let Some(kind) = CgroupFileKind::from_name(name) {
            return self.file_entry(kind);
        }
        let reference = child_reference(&self.this, name)?;
        let child = self
            .cgroup
            .lookup_child(name)
            .map_err(cgroup_error_to_vfs_error)?;
        Ok(self.child_dir_entry(reference, child))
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

    fn metadata(&self) -> VfsResult<Metadata> {
        let mut metadata = self.node.metadata()?;
        let permissions = self.cgroup.directory_permissions();
        metadata.uid = permissions.uid;
        metadata.gid = permissions.gid;
        metadata.mode = NodePermission::from_bits_truncate(permissions.mode);
        Ok(metadata)
    }

    fn update_metadata(&self, mut update: MetadataUpdate) -> VfsResult<()> {
        let mode = update.mode.take().map(|mode| mode.bits());
        let owner = update.owner.take();
        self.node.update_metadata(update)?;
        if mode.is_some() || owner.is_some() {
            self.cgroup.update_directory_permissions(mode, owner);
        }
        Ok(())
    }

    fn filesystem(&self) -> &dyn FilesystemOps;

    fn sync(&self, data_only: bool) -> VfsResult<()>;

    fn shared_inode_lock(&self) -> Option<axfs_ng_vfs::InodeLock>;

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

    fn namespace_lookup_policy(&self, _: &str) -> NamespaceLookupPolicy {
        NamespaceLookupPolicy::Revalidate
    }

    fn lookup_in(&self, access: NamespaceAccess<'_>, key: &NameKey) -> VfsResult<DirEntry> {
        access.check_domain(self.fs.domain())?;
        self.lookup_binding(key.as_str())
    }

    fn revalidate_child_in(
        &self,
        access: NamespaceAccess<'_>,
        key: &NameKey,
        expected: &DirEntry,
    ) -> VfsResult<bool> {
        access.check_domain(self.fs.domain())?;
        if !core::ptr::addr_eq(
            expected.filesystem(),
            self.fs.as_ref() as &dyn FilesystemOps,
        ) {
            return Ok(false);
        }
        let name = key.as_str();
        if let Some(kind) = CgroupFileKind::from_name(name) {
            return Ok(kind.is_available(&self.cgroup)
                && expected.as_file().is_ok_and(|file| {
                    self.inode.controls[kind as usize]
                        .get()
                        .is_some_and(|owner| Arc::ptr_eq(file.inner(), owner.inner()))
                }));
        }
        let Ok(expected) = expected.downcast::<Self>() else {
            return Ok(false);
        };
        match self.cgroup.lookup_child(name) {
            Ok(child) => Ok(Arc::ptr_eq(&child, &expected.cgroup)),
            Err(CgroupError::NotFound) => Ok(false),
            Err(error) => Err(cgroup_error_to_vfs_error(error)),
        }
    }

    fn is_cacheable(&self) -> bool {
        false
    }

    fn has_children(&self) -> VfsResult<bool> {
        // Under the VFS writer, do not use read_dir -> DirNode::lookup.
        Ok(!self.cgroup.child_names().is_empty())
    }

    fn namespace_mut_ops(&self) -> VfsResult<&dyn NamespaceDirMutOps> {
        Ok(self)
    }
}

impl NamespaceDirMutOps for CgroupDir {
    fn create_in(
        &self,
        _txn: &mut NamespaceWrite<'_>,
        slot: &CanonicalSlot<'_>,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> NamespaceOutcome<InstallEffect> {
        let name = slot.key().as_str();
        if crate::cgroup::is_interface_file_name(name) {
            return NamespaceOutcome::rejected(InstallEffect::Unchanged, VfsError::AlreadyExists);
        }
        if spec != CreateSpec::Directory {
            return NamespaceOutcome::rejected(
                InstallEffect::Unchanged,
                VfsError::OperationNotPermitted,
            );
        }
        // Prepare the known VFS parent before the atomic native publication.
        let reference = Reference::new(Some(slot.parent().clone()), name.into());
        match self.cgroup.create_child_with_permissions(
            name,
            ax_cgroup::CgroupPermissions {
                uid: attr.uid,
                gid: attr.gid,
                mode: attr.permission.bits(),
            },
        ) {
            Ok(child) => NamespaceOutcome::committed(InstallEffect::Installed(
                self.child_dir_entry(reference, child),
            )),
            Err(error) => NamespaceOutcome::rejected(
                InstallEffect::Unchanged,
                cgroup_error_to_vfs_error(error),
            ),
        }
    }

    fn link_in(
        &self,
        _txn: &mut NamespaceWrite<'_>,
        _slot: &CanonicalSlot<'_>,
        _source: &DirEntry,
    ) -> NamespaceOutcome<InstallEffect> {
        NamespaceOutcome::rejected(InstallEffect::Unchanged, VfsError::OperationNotPermitted)
    }

    fn unlink_in(
        &self,
        _txn: &mut NamespaceWrite<'_>,
        slot: &CanonicalSlot<'_>,
    ) -> NamespaceOutcome<RemoveEffect> {
        let name = slot.key().as_str();
        if crate::cgroup::is_interface_file_name(name) {
            return NamespaceOutcome::rejected(
                RemoveEffect::Unchanged,
                VfsError::OperationNotPermitted,
            );
        }
        // All native namespace writers use this domain. The selected name
        // still denotes the same child until remove_child commits.
        match self.cgroup.remove_child(name) {
            Err(CgroupError::DirectoryNotEmpty) => {
                NamespaceOutcome::rejected(RemoveEffect::Unchanged, VfsError::ResourceBusy)
            }
            Ok(()) => NamespaceOutcome::committed(RemoveEffect::Removed),
            Err(error) => NamespaceOutcome::rejected(
                RemoveEffect::Unchanged,
                cgroup_error_to_vfs_error(error),
            ),
        }
    }

    fn rename_in(
        &self,
        _txn: &mut NamespaceWrite<'_>,
        _source: &CanonicalSlot<'_>,
        target: &CanonicalSlot<'_>,
        _options: RenameOptions,
    ) -> NamespaceOutcome<RenameEffect> {
        NamespaceOutcome::rejected(
            RenameEffect {
                source: SlotAfter::Source,
                target: if target.entry().is_some() {
                    SlotAfter::Target
                } else {
                    SlotAfter::Absent
                },
            },
            VfsError::OperationNotPermitted,
        )
    }
}

fn cgroup_error_to_vfs_error(error: CgroupError) -> VfsError {
    match error {
        CgroupError::NotInitialized | CgroupError::InvalidInput => VfsError::InvalidInput,
        CgroupError::NotFound => VfsError::NotFound,
        CgroupError::PermissionDenied => VfsError::PermissionDenied,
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
        move |fs| CgroupDir::new_maker(fs, root, Arc::new(CgroupInodes::default())),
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
