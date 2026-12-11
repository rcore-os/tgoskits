use alloc::{
    boxed::Box,
    string::String,
    sync::{Arc, Weak},
};
use core::any::Any;

use ax_fs_ng::vfs::{DefaultLinkResolver, FollowTarget, LinkResolver};
use axfs_ng_vfs::{
    DirEntry, FilesystemOps, Location, Metadata, MetadataUpdate, NamespaceAccess, NodeOps,
    NodeType, Reference, SymlinkOps, VfsError, VfsResult,
};
use inherit_methods_macro::inherit_methods;
use linux_raw_sys::general::{O_ACCMODE, O_PATH, O_RDONLY, O_RDWR, O_WRONLY};

use super::{
    SimpleFs,
    proc::{
        ProcBinding, ProcInodeKind, ProcInodes, ProcNode, ThreadDirectoryKind, ThreadEntry,
        keep_proc_lookup_owner, require_lookup_task, require_proc_task,
    },
    static_dir::mode,
};
use crate::{
    file::{
        Directory, FD_TABLE, File, FileLike, MountTableFile, NsFd, Pipe, memfd::Memfd,
    },
    task::{UserTaskRef, WeakUserTaskRef, try_current_user_task},
};

pub(super) enum MagicKind {
    Fd { fd: usize, installation: Weak<()> },
    Root,
    Cwd,
    Exe,
    Namespace(NamespaceEntry),
}

/// Namespace kinds under `ns/`. The enum doubles as the structured identity
/// component of [`ProcInodeKind::NsEntry`], so it carries a total order.
#[derive(
    Clone,
    Copy,
    Eq,
    Ord,
    PartialEq,
    PartialOrd,
    strum::EnumIter,
    strum::EnumString,
    strum::IntoStaticStr,
)]
#[strum(serialize_all = "snake_case")]
pub(super) enum NamespaceEntry {
    Uts,
    Ipc,
    Mnt,
    Pid,
    Net,
    User,
    Cgroup,
}

struct ProcMagicLink {
    node: ProcNode,
    task: WeakUserTaskRef,
    kind: MagicKind,
}

/// Creates a magic link carrying the registry-backed identity of its backing
/// entity. Target resolution and readlink semantics are unchanged.
pub(super) fn magic_entry(
    fs: Arc<SimpleFs>,
    inodes: Arc<ProcInodes>,
    view_kind: ThreadDirectoryKind,
    weak: WeakUserTaskRef,
    kind: MagicKind,
    reference: Reference,
    access: Option<NamespaceAccess<'_>>,
) -> VfsResult<DirEntry> {
    let task = require_lookup_task(&weak, access)?;
    let thread = task.as_thread();
    let cred = thread.cred();
    let identity_kind = match kind {
        MagicKind::Namespace(entry) => ProcInodeKind::NsEntry(view_kind, entry),
        MagicKind::Root => ProcInodeKind::ThreadChild(view_kind, ThreadEntry::Root),
        MagicKind::Cwd => ProcInodeKind::ThreadChild(view_kind, ThreadEntry::Cwd),
        MagicKind::Exe => ProcInodeKind::ThreadChild(view_kind, ThreadEntry::Exe),
        // fd links resolve through magic_fd_entry with an installation token.
        MagicKind::Fd { .. } => return Err(VfsError::InvalidInput),
    };
    let identity = inodes.node(
        &fs,
        &thread.pid_identity(),
        identity_kind,
        NodeType::Symlink,
        0o777,
        None,
    )?;
    let node = ProcNode::from_identity(identity);
    make_magic_entry(node, weak, kind, reference, (cred.euid, cred.egid), 0o777)
}

pub(super) fn magic_fd_entry(
    fs: Arc<SimpleFs>,
    inodes: &ProcInodes,
    weak: WeakUserTaskRef,
    kind: ThreadDirectoryKind,
    fd: usize,
    reference: Reference,
    access: Option<NamespaceAccess<'_>>,
) -> VfsResult<DirEntry> {
    let task = require_lookup_task(&weak, access)?;
    let thread = task.as_thread();
    let cred = thread.cred();
    let table = thread.clone_scope_item(&FD_TABLE);
    let (file, slot) = table.proc_descriptor(fd).ok_or(VfsError::NotFound)?;
    let flags = file.open_flags();
    keep_proc_lookup_owner(access, (file, table));
    let bits = if flags & O_PATH != 0 {
        0
    } else {
        match flags & O_ACCMODE {
            O_RDONLY => 0o500,
            O_WRONLY => 0o300,
            O_RDWR => 0o700,
            _ => 0,
        }
    };
    let identity = inodes.node(
        &fs,
        &thread.pid_identity(),
        ProcInodeKind::FdSlot(kind, fd),
        NodeType::Symlink,
        bits,
        Some(&slot),
    )?;
    let node = ProcNode::from_identity(identity);
    let entry = make_magic_entry(
        node,
        weak,
        MagicKind::Fd {
            fd,
            installation: Arc::downgrade(&slot),
        },
        reference,
        (cred.euid, cred.egid),
        bits,
    )?;
    ProcBinding::Fd(weak, fd, Arc::downgrade(&slot)).attach(&entry);
    Ok(entry)
}

fn make_magic_entry(
    node: ProcNode,
    weak: WeakUserTaskRef,
    kind: MagicKind,
    reference: Reference,
    owner: (u32, u32),
    bits: u16,
) -> VfsResult<DirEntry> {
    node.update_metadata(MetadataUpdate {
        // The shared identity is revalidated per lookup; a descriptor's mode
        // mirrors its current open flags.
        mode: Some(mode(bits)),
        owner: Some(owner),
        ..Default::default()
    })?;
    Ok(DirEntry::new_symlink(
        Arc::new(ProcMagicLink {
            node,
            task: weak,
            kind,
        }),
        reference,
    ))
}

#[inherit_methods(from = "self.node")]
impl NodeOps for ProcMagicLink {
    fn inode(&self) -> u64;
    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()>;
    fn filesystem(&self) -> &dyn FilesystemOps;
    fn sync(&self, data_only: bool) -> VfsResult<()>;

    fn metadata(&self) -> VfsResult<Metadata> {
        let mut metadata = self.node.metadata()?;
        metadata.size = self.len()?;
        Ok(metadata)
    }

    fn len(&self) -> VfsResult<u64> {
        Ok(if matches!(self.kind, MagicKind::Fd { .. }) {
            64
        } else {
            0
        })
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

/// Procfs links use the read-only ptrace policy with filesystem credentials.
fn check_access(current: &UserTaskRef, target: &UserTaskRef) -> VfsResult<()> {
    let caller = current.as_thread();
    let target = target.as_thread();
    if Arc::ptr_eq(&caller.proc_data, &target.proc_data) {
        return Ok(());
    }
    let from = caller.cred();
    let to = target.cred();
    let caller_ns = caller.proc_data.namespace_snapshot();
    let target_ns = target.proc_data.namespace_snapshot();
    let same_ns = Arc::ptr_eq(&caller_ns.user_ns, &target_ns.user_ns);
    if from.has_cap_sys_ptrace() && (same_ns || caller_ns.in_initial_user_ns()) {
        return Ok(());
    }
    if same_ns
        && [to.uid, to.euid, to.suid]
            .iter()
            .all(|id| *id == from.fsuid)
        && [to.gid, to.egid, to.sgid]
            .iter()
            .all(|id| *id == from.fsgid)
        && target.proc_data.dumpable() == 1
        && to.cap_permitted & !from.cap_effective == 0
    {
        Ok(())
    } else {
        Err(VfsError::PermissionDenied)
    }
}

enum Target {
    Location(Location),
    Opaque(ProcTerminal),
}

pub(crate) enum ProcTerminal {
    Descriptor(Arc<dyn FileLike>),
    Namespace(Arc<NsFd>),
}

impl ProcTerminal {
    pub(crate) fn into_file_like(self) -> Arc<dyn FileLike> {
        match self {
            Self::Descriptor(file) => file,
            Self::Namespace(ns) => ns,
        }
    }
}

fn file_location(file: &dyn FileLike) -> Option<Location> {
    if let Some(dir) = file.downcast_ref::<Directory>() {
        return Some(dir.inner().clone());
    }
    if let Some(pipe) = file.downcast_ref::<Pipe>() {
        return pipe
            .named_file()
            .map(|file| file.inner().location().clone());
    }
    if let Some(table) = file.downcast_ref::<MountTableFile>() {
        return Some(table.inner().inner().location().clone());
    }
    if let Some(memfd) = file.downcast_ref::<Memfd>() {
        return Some(memfd.inner().inner().location().clone());
    }
    file.downcast_ref::<File>()
        .map(|file| file.inner().location().clone())
}

impl ProcMagicLink {
    fn target(&self) -> VfsResult<Target> {
        let target = require_proc_task(&self.task)?;
        let current = try_current_user_task()
            .map_err(|_| VfsError::BadState)?
            .ok_or(VfsError::PermissionDenied)?;
        check_access(&current, &target)?;

        let thread = target.as_thread();
        let location = match &self.kind {
            MagicKind::Fd { fd, installation } => {
                // Revalidate the installation after checking permission. The
                // link itself owns neither the task nor the installed file.
                let table = thread.clone_scope_item(&FD_TABLE);
                let file = table
                    .pin_proc_descriptor(*fd, installation)
                    .ok_or(VfsError::NotFound)?;
                return Ok(match file_location(file.as_ref()) {
                    Some(location) => Target::Location(location),
                    None => Target::Opaque(ProcTerminal::Descriptor(file)),
                });
            }
            MagicKind::Root | MagicKind::Cwd => {
                let fs = thread.fs_context().ok_or(VfsError::NotFound)?;
                let fs = fs.lock();
                if matches!(self.kind, MagicKind::Root) {
                    fs.root_dir().clone()
                } else {
                    fs.current_dir().clone()
                }
            }
            MagicKind::Exe => {
                let mm = thread
                    .proc_data
                    .pin_aspace()
                    .map_err(|_| VfsError::NotFound)?;
                let location = mm.lock().executable_location();
                location.ok_or(VfsError::NotFound)?
            }
            MagicKind::Namespace(kind) => {
                let ns = thread.proc_data.namespace_snapshot();
                let value = match kind {
                    NamespaceEntry::Uts => NsFd::Uts(ns.uts_ns.clone()),
                    NamespaceEntry::Ipc => NsFd::Ipc(ns.ipc_ns.clone()),
                    NamespaceEntry::Mnt => {
                        let fs = thread.fs_context().ok_or(VfsError::NotFound)?;
                        let mount = fs.lock().mount_namespace().clone();
                        NsFd::Mnt(mount)
                    }
                    NamespaceEntry::Pid => NsFd::Pid(thread.active_pid_namespace()),
                    NamespaceEntry::Net => NsFd::Net(ns.net_ns.clone()),
                    NamespaceEntry::User => NsFd::User(ns.user_ns.clone()),
                    NamespaceEntry::Cgroup => NsFd::Cgroup(ns.cgroup_ns.clone()),
                };
                return Ok(Target::Opaque(ProcTerminal::Namespace(Arc::new(value))));
            }
        };
        Ok(Target::Location(location))
    }
}

impl SymlinkOps for ProcMagicLink {
    fn read_link(&self) -> VfsResult<String> {
        match self.target()? {
            Target::Location(location) => {
                let display = location.display_path(None)?;
                let mut path = String::from(display.path.as_str());
                if display.deleted {
                    path.push_str(" (deleted)");
                }
                Ok(path)
            }
            Target::Opaque(ProcTerminal::Descriptor(file)) => Ok(file.path().into_owned()),
            Target::Opaque(ProcTerminal::Namespace(ns)) => Ok(ns.path().into_owned()),
        }
    }
}

#[derive(Default)]
pub(crate) struct StarryLinkResolver;

pub(crate) fn starry_link_resolver() -> Box<dyn LinkResolver> {
    Box::new(LocationLinkResolver)
}

impl StarryLinkResolver {
    fn is_magic(link: &Location) -> bool {
        link.entry().downcast::<ProcMagicLink>().is_ok()
    }
}

impl LinkResolver<ProcTerminal> for StarryLinkResolver {
    fn uses_vfs_symlink_text(&self, link: &Location) -> bool {
        // Only the branch delegated to DefaultLinkResolver is an ordinary read.
        !Self::is_magic(link)
    }

    fn is_magic_link(&self, link: &Location) -> bool {
        Self::is_magic(link)
    }

    fn resolve_link(&mut self, link: &Location) -> VfsResult<FollowTarget<ProcTerminal>> {
        let Ok(source) = link.entry().downcast::<ProcMagicLink>() else {
            return DefaultLinkResolver.resolve_link(link);
        };
        match source.target()? {
            Target::Location(location) => Ok(FollowTarget::Jump(location)),
            Target::Opaque(target) => Ok(FollowTarget::Terminal(target)),
        }
    }
}

struct LocationLinkResolver;

impl LinkResolver for LocationLinkResolver {
    fn uses_vfs_symlink_text(&self, link: &Location) -> bool {
        StarryLinkResolver.uses_vfs_symlink_text(link)
    }

    fn is_magic_link(&self, link: &Location) -> bool {
        StarryLinkResolver.is_magic_link(link)
    }

    fn resolve_link(&mut self, link: &Location) -> VfsResult<FollowTarget> {
        match StarryLinkResolver.resolve_link(link)? {
            FollowTarget::Path(path) => Ok(FollowTarget::Path(path)),
            FollowTarget::Jump(location) => Ok(FollowTarget::Jump(location)),
            FollowTarget::Terminal(_) => Err(VfsError::NotADirectory),
        }
    }
}
