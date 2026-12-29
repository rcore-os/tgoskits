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
    inode::{ProcInodeKind, ProcInodes},
    magic::{MagicKind, magic_entry, magic_fd_entry},
    memory::{
        ProcMemFile, render_thread_auxv, render_thread_maps, render_thread_stat,
        render_thread_statm,
    },
    mount_table_node,
    schema::{NamespaceEntry, NetEntry, ThreadDirectoryKind, ThreadEntry},
    status::ProcStatusFile,
    syscall::proc_syscall_seq,
    system::{render_proc_net_arp, render_proc_net_dev, render_proc_net_snmp},
    user_namespace::{IdMapKind, id_map_node},
};
use crate::{
    file::{MountTableFormat, PidFd},
    namespace::NetNamespaceView,
    pseudofs::{
        NodeOpsMux, RwFile, SeqObject, SimpleFile, SimpleFileOperation, SpecialFsFile,
        static_dir::{FIRST_CHILD, make_entry, mode, set_mode},
    },
    task::{
        PidNumber, PidView, Process, ROOT_PID_NS, Tid, UserTaskRef, WeakUserTaskRef,
        current_user_task, get_zombie_cred,
    },
};

struct ProcessTaskDir {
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
    if limit == 0 {
        return Vec::new();
    }
    let Ok(Some(task)) = upgrade_proc_task(task) else {
        return Vec::new();
    };
    let Some(table) = task.as_thread().fd_table() else {
        return Vec::new();
    };
    let mut copied = [0usize; PROC_DIR_BATCH];
    let mut count = 0;
    {
        let table = table.read();
        let Some(last) = table.last_id() else {
            return Vec::new();
        };
        let mut cursor = first;
        while count < limit && cursor <= last {
            let Some(fd) = table.next_installed_in_range(cursor, last) else {
                break;
            };
            copied[count] = fd;
            count += 1;
            cursor = fd + 1;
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
    let Some(table) = task.as_thread().fd_table() else {
        return FIRST_CHILD;
    };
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
        let fs = self.inodes.fs.clone();
        let task = require_lookup_task(&self.task, access)?;
        let fd = parse_number(name)? as usize;
        let fd_table = task.as_thread().fd_table().ok_or(VfsError::NotFound)?;
        // Sampling the file and its installation token happens in one short
        // critical section; the token keeps a closed or reused fd from
        // inheriting the previous installation's identity.
        let (file, slot) =
            crate::file::sample_proc_descriptor(&fd_table, fd).ok_or(VfsError::NotFound)?;
        let pidfd = file.downcast_ref::<PidFd>().map(PidFd::identity);
        access.defer_drop((file, fd_table));
        let identity_kind = ProcInodeKind::FdInfoSlot(self.kind, fd);
        let node = self.inodes.node(
            &task.as_thread().pid_identity(),
            identity_kind,
            NodeType::RegularFile,
            0o400,
            Some(&slot),
        )?;
        // Linux exposes these fields for pidfds. systemd uses `Pid:` to recover
        // the child PID after pidfd_spawn(), with `NSpid:` as a namespace-aware
        // fallback. Other descriptor kinds still have an fdinfo entry, even
        // though Starry does not yet expose their type-specific fields.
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
        let entry = make_entry(node.file(file), reference);
        set_mode(&entry, 0o400, owner)?;
        ProcBinding::Fd(self.task, fd, Arc::downgrade(&slot)).attach(&entry);
        Ok(entry)
    }
}

/// Namespace entries carry the namespace reference selected during lookup.
struct NsDir {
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
            &self.inodes,
            self.kind,
            self.task,
            MagicKind::Namespace(kind),
            reference,
            access,
        )
    }
}

/// Resolve the target network at child lookup, so an open directory follows
/// unshare while an already opened report keeps its original network.
struct NetDir {
    inodes: Arc<ProcInodes>,
    task: WeakUserTaskRef,
    kind: ThreadDirectoryKind,
}

impl ProcDirOps for NetDir {
    fn children_after(&self, after: u64, limit: usize) -> VfsResult<Vec<(u64, Cow<'_, str>)>> {
        use strum::IntoEnumIterator;
        Ok(static_name_batch(
            NetEntry::iter().map(Into::into),
            after,
            limit,
        ))
    }

    fn end_cookie(&self) -> u64 {
        use strum::IntoEnumIterator;
        FIRST_CHILD + NetEntry::iter().count() as u64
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
        let report = name.parse::<NetEntry>().map_err(|_| VfsError::NotFound)?;
        let task = require_lookup_task(&self.task, access)?;
        let thread = task.as_thread();
        let pid = match self.kind {
            ThreadDirectoryKind::Process => thread.proc_data.identity(),
            ThreadDirectoryKind::Thread => thread.pid_identity(),
        };
        let namespaces = thread.proc_data.namespace_snapshot();
        let network = NetNamespaceView::new(namespaces.net_ns.clone());
        access.defer_drop(namespaces);
        let (identity, owner) = network.proc_metadata();
        let node = self.inodes.node(
            &pid,
            ProcInodeKind::NetEntry(self.kind, report),
            NodeType::RegularFile,
            0o444,
            Some(&identity),
        )?;
        let file = SimpleFile::new_regular(self.inodes.fs.clone(), move || {
            Ok(match report {
                NetEntry::Arp => render_proc_net_arp(&network),
                NetEntry::Dev => render_proc_net_dev(&network),
                NetEntry::Snmp => render_proc_net_snmp(&network),
            })
        });
        let entry = make_entry(node.file(file), reference);
        set_mode(&entry, 0o444, owner)?;
        Ok(entry)
    }
}

fn cgroup_file(
    fs: Arc<crate::pseudofs::SimpleFs>,
    group: Arc<crate::task::PidIdentity>,
) -> Arc<SimpleFile> {
    SimpleFile::new_regular(fs, move || {
        let namespaces = current_user_task()
            .as_thread()
            .proc_data
            .namespace_snapshot();
        let reader_root = namespaces.cgroup_ns.lock_irqsave().root();
        let membership = group.cgroup_snapshot().ok_or(VfsError::NotFound)?;
        Ok(membership.proc_line(&reader_root))
    })
}

struct ThreadDir {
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
    let identity = inodes.node(&pid, inode_kind, NodeType::Directory, 0o555, None)?;
    let directory = ThreadDir {
        inodes,
        task: task.map(UserTaskRef::downgrade),
        process: Arc::downgrade(process),
        kind,
        view,
    };
    let entry = make_entry(
        ProcDirectory::with_node(directory, identity).into(),
        reference,
    );
    set_mode(&entry, 0o555, owner)?;
    Ok(entry)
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
        if matches!(name, TASK_ENTRY | "cgroup")
            && matches!(self.kind, ThreadDirectoryKind::Process)
        {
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
        let fs = self.inodes.fs.clone();
        if matches!(self.kind, ThreadDirectoryKind::Process)
            && matches!(name, TASK_ENTRY | "cgroup")
        {
            let process = self.process.upgrade().ok_or(VfsError::NotFound)?;
            let pid = process.identity();
            let task = pid.live_task();
            let owner = proc_directory_owner(task.as_ref(), &process);
            access.defer_drop((process, task));
            // Both the task directory and the process membership remain
            // available while the group is a zombie awaiting reap.
            if name == "cgroup" {
                let bits = ThreadEntry::Cgroup.mode();
                let node = self.inodes.node(
                    &pid,
                    ProcInodeKind::ThreadChild(self.kind, ThreadEntry::Cgroup),
                    NodeType::RegularFile,
                    bits,
                    None,
                )?;
                let entry = make_entry(node.file(cgroup_file(fs, pid)), reference);
                set_mode(&entry, bits, owner)?;
                return Ok(entry);
            }
            let identity = self.inodes.node(
                &pid,
                ProcInodeKind::TaskDirectory,
                NodeType::Directory,
                0o555,
                None,
            )?;
            let entry = make_entry(
                ProcDirectory::with_node(
                    ProcessTaskDir {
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
        let ops = match entry {
            ThreadEntry::Stat => {
                let view = self.view.clone();
                SimpleFile::new_regular(fs, move || render_thread_stat(&task_ref, &view)).into()
            }
            ThreadEntry::Statm => {
                SimpleFile::new_regular(fs, move || render_thread_statm(&task_ref)).into()
            }
            ThreadEntry::Status => SpecialFsFile::new_regular_with_perm(
                fs,
                ProcStatusFile {
                    task: task_ref,
                    view: self.view.clone(),
                    observer: None,
                },
                mode(bits),
            )
            .into(),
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
            ThreadEntry::Syscall => {
                SpecialFsFile::new_regular_with_perm(fs, proc_syscall_seq(task_ref), mode(bits))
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
                    &self.inodes,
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
                    &self.inodes,
                    self.kind,
                    task_ref,
                    MagicKind::Root,
                    reference,
                    access,
                );
            }
            ThreadEntry::Cwd => {
                return magic_entry(
                    &self.inodes,
                    self.kind,
                    task_ref,
                    MagicKind::Cwd,
                    reference,
                    access,
                );
            }
            ThreadEntry::Fd => {
                let identity = self.inodes.node(
                    &pid,
                    ProcInodeKind::ThreadChild(self.kind, entry),
                    NodeType::Directory,
                    bits,
                    None,
                )?;
                ProcDirectory::with_node(
                    ThreadFdDir {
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
                    &pid,
                    ProcInodeKind::ThreadChild(self.kind, entry),
                    NodeType::Directory,
                    bits,
                    None,
                )?;
                ProcDirectory::with_node(
                    ThreadFdInfoDir {
                        inodes: self.inodes.clone(),
                        task: task_ref,
                        kind: self.kind,
                    },
                    identity,
                )
                .into()
            }
            ThreadEntry::UidMap => id_map_node(fs, task_ref, IdMapKind::Uid, mode(bits)),
            ThreadEntry::GidMap => id_map_node(fs, task_ref, IdMapKind::Gid, mode(bits)),
            ThreadEntry::Setgroups => id_map_node(fs, task_ref, IdMapKind::Setgroups, mode(bits)),
            ThreadEntry::Cgroup => cgroup_file(fs, task.as_thread().proc_data.identity()).into(),
            ThreadEntry::Ns => {
                let identity = self.inodes.node(
                    &pid,
                    ProcInodeKind::ThreadChild(self.kind, entry),
                    NodeType::Directory,
                    bits,
                    None,
                )?;
                ProcDirectory::with_node(
                    NsDir {
                        inodes: self.inodes.clone(),
                        task: task_ref,
                        kind: self.kind,
                    },
                    identity,
                )
                .into()
            }
            ThreadEntry::Net => {
                let identity = self.inodes.node(
                    &pid,
                    ProcInodeKind::ThreadChild(self.kind, entry),
                    NodeType::Directory,
                    bits,
                    None,
                )?;
                ProcDirectory::with_node(
                    NetDir {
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
            NodeOpsMux::File(inner) => self
                .inodes
                .node(
                    &pid,
                    ProcInodeKind::ThreadChild(self.kind, entry),
                    NodeType::RegularFile,
                    bits,
                    None,
                )?
                .file(inner),
            ops => ops,
        };
        let entry = make_entry(ops, reference);
        set_mode(&entry, bits, owner)?;
        Ok(entry)
    }
}
