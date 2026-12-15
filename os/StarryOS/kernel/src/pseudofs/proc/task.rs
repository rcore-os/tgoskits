//! Process and thread directory schemas and entry construction.

use alloc::{
    borrow::Cow,
    format,
    string::ToString,
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::ffi::CStr;

use axfs_ng_vfs::{DirEntry, NamespaceAccess, NodeType, Reference, VfsError, VfsResult};

use super::{
    directory::{
        PROC_DIR_BATCH, ProcBinding, ProcDirOps, ProcDirectory, ProcPidRole, numeric_name_batch,
        parse_number, require_lookup_task, require_proc_task, static_name_batch, upgrade_proc_task,
    },
    inode::{ProcInodeKind, ProcInodes, dynamic_file_entry, file_with_identity},
    magic::{MagicKind, NamespaceEntry, magic_entry, magic_fd_entry},
    memory::{
        ProcMemFile, render_thread_auxv, render_thread_maps, render_thread_stat,
        render_thread_statm,
    },
    mount_table_node,
    status::render_thread_status,
};
use crate::{
    file::{FD_TABLE, MountTableFormat, PidFd},
    pseudofs::{
        NodeOpsMux, RwFile, SeqObject, SimpleFile, SimpleFileOperation, SimpleFs, SpecialFsFile,
        static_dir::{FIRST_CHILD, make_entry, mode, set_mode},
    },
    task::{
        AX_FILE_LIMIT, Cred, PidNumber, PidView, Process, ROOT_PID_NS, Thread, Tid, UserTaskRef,
        WeakUserTaskRef, current_user_task, get_zombie_cred,
    },
};

/// Linux `new_idmap_permitted`: without the capability in the initial user
/// namespace, a writer may map only its own id.
fn may_map_id(
    outside: u32,
    count: u32,
    own_id: impl Fn(&Cred) -> u32,
    privileged: impl Fn(&Cred) -> bool,
) -> bool {
    let writer = current_user_task();
    let thread = writer.as_thread();
    let cred = thread.cred();
    let cred: &Cred = &cred;
    (count == 1 && outside == own_id(cred))
        || (privileged(cred) && thread.proc_data.namespace_snapshot().in_initial_user_ns())
}
struct ProcessTaskDir {
    fs: Arc<SimpleFs>,
    inodes: Arc<ProcInodes>,
    process: Weak<Process>,
    view: PidView,
}

impl ProcessTaskDir {
    /// The group's threads as ascending namespace-visible numbers.
    fn visible_thread_numbers(&self, process: &Arc<Process>) -> Vec<u32> {
        process
            .threads()
            .into_iter()
            .filter_map(|tid| {
                let identity = ROOT_PID_NS.lookup(tid.into())?;
                let task = identity.live_task()?;
                Arc::ptr_eq(&task.as_thread().proc_data.proc, process)
                    .then(|| self.view.visible_number(&identity).map(PidNumber::get))
                    .flatten()
            })
            .collect()
    }
}

impl ProcDirOps for ProcessTaskDir {
    fn children_after(&self, after: u64, limit: usize) -> VfsResult<Vec<(u64, Cow<'_, str>)>> {
        let Some(process) = self.process.upgrade() else {
            return Ok(Vec::new());
        };
        let mut numbers = self.visible_thread_numbers(&process);
        numbers.sort_unstable();
        Ok(numeric_name_batch(&numbers, after, limit))
    }

    fn end_cookie(&self) -> u64 {
        let Some(process) = self.process.upgrade() else {
            return FIRST_CHILD;
        };
        let mut numbers = self.visible_thread_numbers(&process);
        numbers.sort_unstable();
        numbers
            .last()
            .map_or(FIRST_CHILD, |&max| FIRST_CHILD + u64::from(max) + 1)
    }

    fn lookup_child(
        &self,
        name: &str,
        reference: Reference,
        access: NamespaceAccess<'_>,
    ) -> VfsResult<DirEntry> {
        let process = self.process.upgrade().ok_or(VfsError::NotFound)?;
        access.defer_drop(process.clone());
        let number = PidNumber::try_from(parse_number(name)?).map_err(|_| VfsError::NotFound)?;
        let identity = self
            .view
            .resolve_identity(number)
            .map_err(|_| VfsError::NotFound)?;
        if !identity.has_role::<Tid>() {
            return Err(VfsError::NotFound);
        }
        let task = identity.live_task().ok_or(VfsError::NotFound)?;
        access.defer_drop(task.clone());
        if !Arc::ptr_eq(&task.as_thread().proc_data.proc, &process) {
            return Err(VfsError::NotFound);
        }
        let entry = thread_directory(
            self.fs.clone(),
            self.inodes.clone(),
            Some(&task),
            &process,
            ThreadDirectoryKind::Thread,
            self.view.clone(),
            reference,
        )?;
        ProcBinding::Pid(
            self.view.clone(),
            number,
            Arc::downgrade(&identity),
            ProcPidRole::MemberThread(task.downgrade()),
        )
        .attach(&entry);
        Ok(entry)
    }
}
/// The /proc/[pid]/fd directory
struct ThreadFdDir {
    fs: Arc<SimpleFs>,
    inodes: Arc<ProcInodes>,
    task: WeakUserTaskRef,
    kind: ThreadDirectoryKind,
}

/// Copies installed descriptor numbers from the cursor into a fixed buffer.
/// No allocation or name construction occurs under the fd-table read lock.
fn fd_name_batch(
    task: &WeakUserTaskRef,
    after: u64,
    limit: usize,
) -> Vec<(u64, Cow<'static, str>)> {
    let first = after
        .checked_sub(FIRST_CHILD)
        .map_or(0, |fd| fd.saturating_add(1));
    let Ok(first) = usize::try_from(first) else {
        return Vec::new();
    };
    let limit = limit.min(PROC_DIR_BATCH);
    if first >= AX_FILE_LIMIT || limit == 0 {
        return Vec::new();
    }
    let Ok(Some(task)) = upgrade_proc_task(task) else {
        return Vec::new();
    };
    let mut copied = [0usize; PROC_DIR_BATCH];
    let mut count = 0;
    {
        let table = task.as_thread().clone_scope_item(&FD_TABLE);
        let table = table.read();
        for fd in first..AX_FILE_LIMIT {
            if table.get(fd).is_none() {
                continue;
            }
            copied[count] = fd;
            count += 1;
            if count == limit {
                break;
            }
        }
    }
    copied[..count]
        .iter()
        .map(|&fd| (FIRST_CHILD + fd as u64, Cow::Owned(fd.to_string())))
        .collect()
}

fn fd_end_cookie(task: &WeakUserTaskRef) -> u64 {
    let Ok(Some(task)) = upgrade_proc_task(task) else {
        return FIRST_CHILD;
    };
    let table = task.as_thread().clone_scope_item(&FD_TABLE);
    table
        .read()
        .last_id()
        .map_or(FIRST_CHILD, |fd| FIRST_CHILD + fd as u64 + 1)
}

impl ProcDirOps for ThreadFdDir {
    fn children_after(&self, after: u64, limit: usize) -> VfsResult<Vec<(u64, Cow<'_, str>)>> {
        Ok(fd_name_batch(&self.task, after, limit))
    }

    fn end_cookie(&self) -> u64 {
        fd_end_cookie(&self.task)
    }

    fn lookup_child(
        &self,
        name: &str,
        reference: Reference,
        access: NamespaceAccess<'_>,
    ) -> VfsResult<DirEntry> {
        magic_fd_entry(
            self.fs.clone(),
            &self.inodes,
            self.task,
            self.kind,
            parse_number(name)? as usize,
            reference,
            access,
        )
    }
}

/// The /proc/[pid]/fdinfo directory.
struct ThreadFdInfoDir {
    fs: Arc<SimpleFs>,
    inodes: Arc<ProcInodes>,
    task: WeakUserTaskRef,
    kind: ThreadDirectoryKind,
}

impl ProcDirOps for ThreadFdInfoDir {
    fn children_after(&self, after: u64, limit: usize) -> VfsResult<Vec<(u64, Cow<'_, str>)>> {
        Ok(fd_name_batch(&self.task, after, limit))
    }

    fn end_cookie(&self) -> u64 {
        fd_end_cookie(&self.task)
    }

    fn lookup_child(
        &self,
        name: &str,
        reference: Reference,
        access: NamespaceAccess<'_>,
    ) -> VfsResult<DirEntry> {
        let fs = self.fs.clone();
        let task = require_lookup_task(&self.task, access)?;
        let fd = parse_number(name)? as usize;
        let fd_table = task.as_thread().clone_scope_item(&FD_TABLE);
        // Sampling the file and its installation token happens in one short
        // critical section; the token keeps a closed or reused fd from
        // inheriting the previous installation's identity.
        let (file, slot) = fd_table.proc_descriptor(fd).ok_or(VfsError::NotFound)?;
        let pidfd = file.downcast_ref::<PidFd>().map(PidFd::identity);
        access.defer_drop((file, fd_table));
        let identity_kind = ProcInodeKind::FdInfoSlot(self.kind, fd);
        let (ino, meta_node) = self.inodes.node(
            &fs,
            &task.as_thread().pid_identity(),
            identity_kind,
            NodeType::RegularFile,
            0o400,
            Some(&slot),
        )?;
        // Linux exposes these fields for pidfds. systemd uses `Pid:` to recover
        // the child PID after pidfd_spawn(), with `NSpid:` as a namespace-aware
        // fallback. Other descriptor kinds still have an fdinfo entry, even
        // though StarryOS does not yet expose their type-specific fields.
        let cred = task.as_thread().cred();
        let owner = (cred.euid, cred.egid);
        let file = match pidfd {
            None => SimpleFile::new_regular(fs, || Ok(Vec::new())),
            Some(identity) => {
                let view = PidView::new(task.as_thread().active_pid_namespace());
                SimpleFile::new_regular(fs, move || {
                    // Linux pidfd_show_fdinfo reports the PID while PIDTYPE_PID is
                    // attached, including a zombie that has not been reaped yet.
                    let pids: Vec<i32> = if !identity.has_role::<Tid>() {
                        vec![-1]
                    } else {
                        view.nspid_chain(&identity)
                            .map(|pids| pids.into_iter().map(|pid| pid.get() as i32).collect())
                            .unwrap_or_else(|| vec![0])
                    };
                    let pid = pids[0];
                    let nspid = pids
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(" ");
                    Ok(format!("Pid:\t{pid}\nNSpid:\t{nspid}\n").into_bytes())
                })
            }
        };
        let entry = make_entry(file_with_identity((ino, meta_node), file), reference);
        set_mode(&entry, 0o400, owner)?;
        ProcBinding::Fd(self.task, fd, Arc::downgrade(&slot)).attach(&entry);
        Ok(entry)
    }
}

/// Namespace entries carry the namespace reference selected during lookup.
struct NsDir {
    fs: Arc<SimpleFs>,
    inodes: Arc<ProcInodes>,
    task: WeakUserTaskRef,
    kind: ThreadDirectoryKind,
}

impl ProcDirOps for NsDir {
    fn children_after(&self, after: u64, limit: usize) -> VfsResult<Vec<(u64, Cow<'_, str>)>> {
        use strum::IntoEnumIterator;
        Ok(static_name_batch(
            NamespaceEntry::iter().map(Into::into),
            after,
            limit,
        ))
    }

    fn end_cookie(&self) -> u64 {
        use strum::IntoEnumIterator;
        FIRST_CHILD + NamespaceEntry::iter().count() as u64
    }

    fn child_binding(&self, _: &str) -> Option<ProcBinding> {
        Some(ProcBinding::Task(self.task))
    }

    fn lookup_child(
        &self,
        name: &str,
        reference: Reference,
        access: NamespaceAccess<'_>,
    ) -> VfsResult<DirEntry> {
        let kind = name
            .parse::<NamespaceEntry>()
            .map_err(|_| VfsError::NotFound)?;
        magic_entry(
            self.fs.clone(),
            self.inodes.clone(),
            self.kind,
            self.task,
            MagicKind::Namespace(kind),
            reference,
            access,
        )
    }
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum ThreadDirectoryKind {
    Process,
    Thread,
}

struct ThreadDir {
    fs: Arc<SimpleFs>,
    inodes: Arc<ProcInodes>,
    task: Option<WeakUserTaskRef>,
    process: Weak<Process>,
    kind: ThreadDirectoryKind,
    view: PidView,
}

fn proc_directory_owner(task: Option<&UserTaskRef>, process: &Process) -> (u32, u32) {
    task.map(|task| task.as_thread().cred())
        .or_else(|| get_zombie_cred(process))
        .map_or((0, 0), |cred| (cred.euid, cred.egid))
}

pub(super) fn thread_directory(
    fs: Arc<SimpleFs>,
    inodes: Arc<ProcInodes>,
    task: Option<&UserTaskRef>,
    process: &Arc<Process>,
    kind: ThreadDirectoryKind,
    view: PidView,
    reference: Reference,
) -> VfsResult<DirEntry> {
    let owner = proc_directory_owner(task, process);
    let (pid, inode_kind) = match kind {
        ThreadDirectoryKind::Process => (process.identity(), ProcInodeKind::Process),
        ThreadDirectoryKind::Thread => (
            task.ok_or(VfsError::NotFound)?.as_thread().pid_identity(),
            ProcInodeKind::Thread,
        ),
    };
    let identity = inodes.node(&fs, &pid, inode_kind, NodeType::Directory, 0o555, None)?;
    let directory = ThreadDir {
        fs: fs.clone(),
        inodes,
        task: task.map(UserTaskRef::downgrade),
        process: Arc::downgrade(process),
        kind,
        view,
    };
    let entry = make_entry(
        ProcDirectory::maker_with_identity(directory, identity).into(),
        reference,
    );
    set_mode(&entry, 0o555, owner)?;
    Ok(entry)
}
/// The entries of a TGID- or TID-view directory. The enum doubles as the
/// structured identity component of [`ProcInodeKind::ThreadChild`], so it
/// carries a total order.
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
pub(super) enum ThreadEntry {
    Stat,
    Statm,
    Status,
    OomScoreAdj,
    Maps,
    Mem,
    Auxv,
    Mounts,
    Mountinfo,
    Cmdline,
    Comm,
    Exe,
    Environ,
    Root,
    Cwd,
    Fd,
    Fdinfo,
    UidMap,
    GidMap,
    Setgroups,
    Cgroup,
    Ns,
}

impl ThreadEntry {
    fn mode(self) -> u16 {
        match self {
            Self::Environ | Self::Auxv => 0o400,
            Self::Mem => 0o600,
            Self::Comm | Self::OomScoreAdj | Self::UidMap | Self::GidMap | Self::Setgroups => 0o644,
            Self::Fd | Self::Fdinfo => 0o500,
            Self::Ns => 0o511,
            Self::Exe | Self::Root | Self::Cwd => 0o777,
            Self::Stat
            | Self::Statm
            | Self::Status
            | Self::Maps
            | Self::Mounts
            | Self::Mountinfo
            | Self::Cmdline
            | Self::Cgroup => 0o444,
        }
    }
}

/// The TGID table has the group-only `task` entry followed by the TID table.
const TASK_ENTRY: &str = "task";

impl ProcDirOps for ThreadDir {
    fn children_after(&self, after: u64, limit: usize) -> VfsResult<Vec<(u64, Cow<'_, str>)>> {
        use strum::IntoEnumIterator;
        let group = matches!(self.kind, ThreadDirectoryKind::Process);
        Ok(static_name_batch(
            group
                .then_some(TASK_ENTRY)
                .into_iter()
                .chain(ThreadEntry::iter().map(Into::into)),
            after,
            limit,
        ))
    }

    fn end_cookie(&self) -> u64 {
        use strum::IntoEnumIterator;
        let group = matches!(self.kind, ThreadDirectoryKind::Process);
        FIRST_CHILD + (usize::from(group) + ThreadEntry::iter().count()) as u64
    }

    fn child_binding(&self, name: &str) -> Option<ProcBinding> {
        if name == TASK_ENTRY && matches!(self.kind, ThreadDirectoryKind::Process) {
            Some(ProcBinding::Group(self.process.clone()))
        } else {
            self.task.map(ProcBinding::Task)
        }
    }

    fn lookup_child(
        &self,
        name: &str,
        reference: Reference,
        access: NamespaceAccess<'_>,
    ) -> VfsResult<DirEntry> {
        let fs = self.fs.clone();
        if matches!(self.kind, ThreadDirectoryKind::Process) && name == TASK_ENTRY {
            let process = self.process.upgrade().ok_or(VfsError::NotFound)?;
            let pid = process.identity();
            let task = pid.live_task();
            let owner = proc_directory_owner(task.as_ref(), &process);
            access.defer_drop((process, task));
            let identity = self.inodes.node(
                &fs,
                &pid,
                ProcInodeKind::TaskDirectory,
                NodeType::Directory,
                0o555,
                None,
            )?;
            let entry = make_entry(
                ProcDirectory::maker_with_identity(
                    ProcessTaskDir {
                        fs,
                        inodes: self.inodes.clone(),
                        process: self.process.clone(),
                        view: self.view.clone(),
                    },
                    identity,
                )
                .into(),
                reference,
            );
            set_mode(&entry, 0o555, owner)?;
            return Ok(entry);
        }
        let task_ref = self.task.ok_or(VfsError::NotFound)?;
        let task = require_lookup_task(&task_ref, access)?;
        let cred = task.as_thread().cred();
        let owner = (cred.euid, cred.egid);
        let entry = name
            .parse::<ThreadEntry>()
            .map_err(|_| VfsError::NotFound)?;
        let bits = entry.mode();
        // The identity anchor follows the view: a TGID-view child belongs to
        // the process identity, a TID-view child to that thread's identity.
        let pid = match self.kind {
            ThreadDirectoryKind::Process => {
                self.process.upgrade().ok_or(VfsError::NotFound)?.identity()
            }
            ThreadDirectoryKind::Thread => task.as_thread().pid_identity(),
        };
        // Most arms move `fs` into freshly built content; keep one clone for
        // the shared identity attached below.
        let identity_fs = fs.clone();
        let ops = match entry {
            ThreadEntry::Stat => {
                let view = self.view.clone();
                SimpleFile::new_regular(fs, move || render_thread_stat(&task_ref, &view)).into()
            }
            ThreadEntry::Statm => {
                SimpleFile::new_regular(fs, move || render_thread_statm(&task_ref)).into()
            }
            ThreadEntry::Status => {
                let view = self.view.clone();
                SimpleFile::new_regular(fs, move || render_thread_status(&task_ref, &view)).into()
            }
            ThreadEntry::OomScoreAdj => SimpleFile::new_regular(
                fs,
                RwFile::new(move |req| match req {
                    SimpleFileOperation::Read => Ok(Some(
                        require_proc_task(&task_ref)?
                            .as_thread()
                            .oom_score_adj()
                            .to_string()
                            .into_bytes(),
                    )),
                    SimpleFileOperation::Write(data) => {
                        if !data.is_empty() {
                            let value = str::from_utf8(data)
                                .ok()
                                .and_then(|it| it.trim_ascii_end().parse::<i32>().ok())
                                .filter(|value| (-1000..=1000).contains(value))
                                .ok_or(VfsError::InvalidInput)?;
                            require_proc_task(&task_ref)?
                                .as_thread()
                                .set_oom_score_adj(value);
                        }
                        Ok(None)
                    }
                }),
            )
            .into(),
            ThreadEntry::Maps => {
                let seq = SeqObject::new(move || render_thread_maps(&task_ref));
                SpecialFsFile::new_regular_with_perm(fs.clone(), seq, mode(bits)).into()
            }
            ThreadEntry::Mem => {
                SpecialFsFile::new_regular_with_perm(fs, ProcMemFile { task: task_ref }, mode(bits))
                    .into()
            }
            ThreadEntry::Auxv => SimpleFile::new_regular(fs, move || {
                Ok(render_thread_auxv(&require_proc_task(&task_ref)?))
            })
            .into(),
            ThreadEntry::Mounts => {
                mount_table_node(fs, Some(task_ref), MountTableFormat::Mounts).into()
            }
            ThreadEntry::Mountinfo => {
                mount_table_node(fs, Some(task_ref), MountTableFormat::MountInfo).into()
            }
            ThreadEntry::Cmdline => SimpleFile::new_regular(fs, move || {
                let task = require_proc_task(&task_ref)?;
                let cmdline = task.as_thread().proc_data.cmdline();
                let mut buf = Vec::new();
                for arg in cmdline.iter() {
                    buf.extend_from_slice(arg.as_bytes());
                    buf.push(0);
                }
                Ok(buf)
            })
            .into(),
            ThreadEntry::Comm => SimpleFile::new_regular(
                fs,
                RwFile::new(move |req| match req {
                    SimpleFileOperation::Read => {
                        // `/proc/<pid>/comm` must return only the name plus one
                        // trailing newline, with no NUL padding: musl's
                        // pthread_getname_np() reads the file into a 16-byte buffer
                        // and strips just the final byte, so any padding would leave
                        // the newline inside the read-back name and break Envoy's
                        // thread setName() round-trip assertion.
                        let task = require_proc_task(&task_ref)?;
                        let name = task.name();
                        let copy_len = name.len().min(15);
                        let mut bytes = Vec::with_capacity(copy_len + 1);
                        bytes.extend_from_slice(&name.as_bytes()[..copy_len]);
                        bytes.push(b'\n');
                        Ok(Some(bytes))
                    }
                    SimpleFileOperation::Write(data) => {
                        if !data.is_empty() {
                            let mut input = [0; 16];
                            let copy_len = data.len().min(15);
                            input[..copy_len].copy_from_slice(&data[..copy_len]);
                            require_proc_task(&task_ref)?.set_name(
                                CStr::from_bytes_until_nul(&input)
                                    .map_err(|_| VfsError::InvalidInput)?
                                    .to_str()
                                    .map_err(|_| VfsError::InvalidInput)?,
                            );
                        }
                        Ok(None)
                    }
                }),
            )
            .into(),
            ThreadEntry::Exe => {
                return magic_entry(
                    fs,
                    self.inodes.clone(),
                    self.kind,
                    task_ref,
                    MagicKind::Exe,
                    reference,
                    access,
                );
            }
            ThreadEntry::Environ => SimpleFile::new_regular(fs, move || {
                let task = require_proc_task(&task_ref)?;
                let envp = task.as_thread().proc_data.envp();
                let mut buf = Vec::new();
                for env in envp.iter() {
                    buf.extend_from_slice(env.as_bytes());
                    buf.push(0);
                }
                Ok(buf)
            })
            .into(),
            ThreadEntry::Root => {
                return magic_entry(
                    fs,
                    self.inodes.clone(),
                    self.kind,
                    task_ref,
                    MagicKind::Root,
                    reference,
                    access,
                );
            }
            ThreadEntry::Cwd => {
                return magic_entry(
                    fs,
                    self.inodes.clone(),
                    self.kind,
                    task_ref,
                    MagicKind::Cwd,
                    reference,
                    access,
                );
            }
            ThreadEntry::Fd => {
                let identity = self.inodes.node(
                    &fs,
                    &pid,
                    ProcInodeKind::ThreadChild(self.kind, entry),
                    NodeType::Directory,
                    bits,
                    None,
                )?;
                ProcDirectory::maker_with_identity(
                    ThreadFdDir {
                        fs,
                        inodes: self.inodes.clone(),
                        task: task_ref,
                        kind: self.kind,
                    },
                    identity,
                )
                .into()
            }
            ThreadEntry::Fdinfo => {
                let identity = self.inodes.node(
                    &fs,
                    &pid,
                    ProcInodeKind::ThreadChild(self.kind, entry),
                    NodeType::Directory,
                    bits,
                    None,
                )?;
                ProcDirectory::maker_with_identity(
                    ThreadFdInfoDir {
                        fs,
                        inodes: self.inodes.clone(),
                        task: task_ref,
                        kind: self.kind,
                    },
                    identity,
                )
                .into()
            }
            ThreadEntry::UidMap => SimpleFile::new_regular(
                fs,
                RwFile::new(move |req| match req {
                    SimpleFileOperation::Read => {
                        let task = require_proc_task(&task_ref)?;
                        let thr = task.as_thread();
                        let cred = thr.cred();
                        let content = if thr.uid_map_written() || cred.euid != 65534 {
                            format!("         0  {:>10} 4294967295\n", cred.uid)
                        } else {
                            "\n".to_string()
                        };
                        Ok(Some(content.into_bytes()))
                    }
                    SimpleFileOperation::Write(data) => {
                        let input =
                            core::str::from_utf8(data).map_err(|_| VfsError::InvalidInput)?;
                        // Linux uid_map format: <lower_uid> <upper_uid> <count>
                        // Maps UIDs in the parent namespace (lower_uid..lower_uid+count)
                        // to UIDs in this namespace (upper_uid..upper_uid+count).
                        //
                        // StarryOS simplified semantics: we do not maintain namespace
                        // UID mappings; instead we directly set the thread's credentials
                        // to the upper_uid value (the UID this namespace wants to see).
                        // For the common `0 0 1` case (map root to root) this is correct.
                        // For non-trivial mappings this is an intentional simplification
                        // — StarryOS does not implement full user namespacing.
                        let parts: Vec<&str> = input.split_whitespace().collect();
                        if parts.len() >= 3 {
                            let _mapped: u32 =
                                parts[0].parse().map_err(|_| VfsError::InvalidInput)?;
                            let orig: u32 = parts[1].parse().map_err(|_| VfsError::InvalidInput)?;
                            let count: u32 =
                                parts[2].parse().map_err(|_| VfsError::InvalidInput)?;
                            if !may_map_id(orig, count, |cred| cred.euid, Cred::has_cap_setuid) {
                                return Err(VfsError::OperationNotPermitted);
                            }
                            let task = require_proc_task(&task_ref)?;
                            let thr = task.as_thread();
                            let mut cred = (*thr.cred()).clone();
                            cred.uid = orig;
                            cred.euid = orig;
                            cred.suid = orig;
                            cred.fsuid = orig;
                            if orig == 0 {
                                let mask = Cred::cap_mask();
                                cred.cap_permitted = mask;
                                cred.cap_effective = mask;
                                cred.cap_bounding = mask;
                            } else {
                                cred.cap_permitted = 0;
                                cred.cap_effective = 0;
                                cred.cap_ambient = 0;
                            }
                            cred.sanitize_capabilities();
                            Thread::set_cred(thr, cred);
                            thr.set_uid_map_written(true);
                            // Mark the user namespace as UID-mapped so
                            // getuid/geteuid/getresuid return the mapped
                            // value instead of 65534 (nobody).
                            let proc_data = &thr.proc_data;
                            let update = proc_data.namespace_update();
                            let nsproxy = update.snapshot();
                            nsproxy.user_ns.lock_irqsave().uid_mapped = true;
                        }
                        Ok(None)
                    }
                }),
            )
            .into(),
            ThreadEntry::GidMap => SimpleFile::new_regular(
                fs,
                RwFile::new(move |req| match req {
                    SimpleFileOperation::Read => {
                        let task = require_proc_task(&task_ref)?;
                        let thr = task.as_thread();
                        let cred = thr.cred();
                        let content = if thr.gid_map_written() || cred.egid != 65534 {
                            format!("         0  {:>10} 4294967295\n", cred.gid)
                        } else {
                            "\n".to_string()
                        };
                        Ok(Some(content.into_bytes()))
                    }
                    SimpleFileOperation::Write(data) => {
                        let input =
                            core::str::from_utf8(data).map_err(|_| VfsError::InvalidInput)?;
                        // Linux gid_map format: <lower_gid> <upper_gid> <count>
                        // Same simplified semantics as uid_map above.
                        //
                        // StarryOS does not maintain namespace GID mappings;
                        // it directly sets the thread's credentials to upper_gid.
                        let parts: Vec<&str> = input.split_whitespace().collect();
                        if parts.len() >= 3 {
                            let _mapped: u32 =
                                parts[0].parse().map_err(|_| VfsError::InvalidInput)?;
                            let orig: u32 = parts[1].parse().map_err(|_| VfsError::InvalidInput)?;
                            let count: u32 =
                                parts[2].parse().map_err(|_| VfsError::InvalidInput)?;
                            if !may_map_id(orig, count, |cred| cred.egid, Cred::has_cap_setgid) {
                                return Err(VfsError::OperationNotPermitted);
                            }
                            let task = require_proc_task(&task_ref)?;
                            let thr = task.as_thread();
                            let mut cred = (*thr.cred()).clone();
                            cred.gid = orig;
                            cred.egid = orig;
                            cred.sgid = orig;
                            cred.fsgid = orig;
                            cred.sanitize_capabilities();
                            Thread::set_cred(thr, cred);
                            thr.set_gid_map_written(true);
                            let proc_data = &thr.proc_data;
                            let update = proc_data.namespace_update();
                            let nsproxy = update.snapshot();
                            nsproxy.user_ns.lock_irqsave().gid_mapped = true;
                        }
                        Ok(None)
                    }
                }),
            )
            .into(),
            ThreadEntry::Setgroups => SimpleFile::new_regular(
                fs,
                RwFile::new(move |req| match req {
                    SimpleFileOperation::Read => {
                        let task = require_proc_task(&task_ref)?;
                        let thr = task.as_thread();
                        let content = if thr.setgroups_deny() {
                            "deny\n"
                        } else {
                            "allow\n"
                        };
                        Ok(Some(content.as_bytes().to_vec()))
                    }
                    SimpleFileOperation::Write(data) => {
                        let input = core::str::from_utf8(data)
                            .map_err(|_| VfsError::InvalidInput)?
                            .trim();
                        if input == "deny" {
                            require_proc_task(&task_ref)?
                                .as_thread()
                                .set_setgroups_deny(true);
                        } else if input == "allow" {
                            require_proc_task(&task_ref)?
                                .as_thread()
                                .set_setgroups_deny(false);
                        }
                        Ok(None)
                    }
                }),
            )
            .into(),
            ThreadEntry::Cgroup => SimpleFile::new_regular(fs, move || {
                let reader = current_user_task();
                let reader_cgroup_ns = reader
                    .as_thread()
                    .proc_data
                    .namespace_snapshot()
                    .cgroup_ns
                    .clone();
                let reader_root = reader_cgroup_ns.lock().root();
                let task = require_proc_task(&task_ref)?;
                let target_membership = task.as_thread().proc_data.cgroup_node();
                let path = crate::cgroup::relative_path(&reader_root, &target_membership);
                Ok(format!("0::{path}\n"))
            })
            .into(),
            ThreadEntry::Ns => {
                let identity = self.inodes.node(
                    &fs,
                    &pid,
                    ProcInodeKind::ThreadChild(self.kind, entry),
                    NodeType::Directory,
                    bits,
                    None,
                )?;
                ProcDirectory::maker_with_identity(
                    NsDir {
                        fs,
                        inodes: self.inodes.clone(),
                        task: task_ref,
                        kind: self.kind,
                    },
                    identity,
                )
                .into()
            }
        };
        // Regular-file content was built fresh per lookup; attach the shared
        // registry identity so repeated lookups and readdir agree on the
        // inode. Directory and magic entries already carry theirs.
        let ops = match ops {
            NodeOpsMux::File(inner) => dynamic_file_entry(
                &self.inodes,
                &identity_fs,
                &pid,
                self.kind,
                entry,
                bits,
                inner,
            )?,
            ops => ops,
        };
        let entry = make_entry(ops, reference);
        set_mode(&entry, bits, owner)?;
        Ok(entry)
    }
}
