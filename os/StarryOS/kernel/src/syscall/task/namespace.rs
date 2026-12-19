use alloc::sync::Arc;
use core::ops::DerefMut;

use ax_fs_ng::{FS_CONTEXT, FsContextScope, exclusive_fs_context};
use linux_raw_sys::general::{
    CLONE_FILES, CLONE_FS, CLONE_NEWCGROUP, CLONE_NEWIPC, CLONE_NEWNET, CLONE_NEWNS, CLONE_NEWPID,
    CLONE_NEWUSER, CLONE_NEWUTS, O_PATH,
};

use crate::{
    StarryError,
    file::{FD_TABLE, FileTable, NsFd, PidFd, get_file_like},
    namespace::{NsProxy, UserNamespace},
    sync::{RawSpinLock, RawSpinRwLock},
    task::{ProcessNamespaceUpdate, Thread},
};

const UNSHARE_NAMESPACE_FLAGS: u32 = CLONE_NEWUTS
    | CLONE_NEWPID
    | CLONE_NEWNS
    | CLONE_NEWNET
    | CLONE_NEWIPC
    | CLONE_NEWUSER
    | CLONE_NEWCGROUP;

const SUPPORTED_NS_FLAGS: u32 = UNSHARE_NAMESPACE_FLAGS | CLONE_FS | CLONE_FILES;

const SUPPORTED_SETNS_FLAGS: u32 = SUPPORTED_NS_FLAGS & !CLONE_FILES;

/// Capabilities are not scoped to user namespaces yet, so only CAP_SYS_ADMIN
/// held in the initial user namespace may join a namespace.
fn may_join(thread: &Thread) -> bool {
    thread.cred().has_cap_sys_admin() && thread.proc_data.namespace_snapshot().in_initial_user_ns()
}

fn join_mount_namespace(
    thread: &Thread,
    namespace: Arc<axfs_ng_vfs::MountNamespace>,
) -> crate::StarryResult<()> {
    if !thread.cred().has_cap_sys_chroot() {
        return Err(StarryError::OperationNotPermitted);
    }
    exclusive_fs_context()?
        .lock()
        .set_mount_namespace(namespace)?;
    thread.proc_data.set_root_path("/".into());
    thread.proc_data.set_cwd_path("/".into());
    Ok(())
}

type SharedFileTable = Arc<RawSpinRwLock<FileTable>>;

struct PreparedUnshare {
    file_table: Option<SharedFileTable>,
    fs_context: Option<FsContextScope>,
    nsproxy: Option<NsProxy>,
}

impl PreparedUnshare {
    fn prepare(
        flags: u32,
        thread: &Thread,
        namespace_update: Option<&ProcessNamespaceUpdate<'_>>,
    ) -> crate::StarryResult<Self> {
        let file_table = (flags & CLONE_FILES != 0).then(|| {
            Arc::new(RawSpinRwLock::new(
                crate::file::current_fd_table().read().clone(),
            ))
        });

        let mut nsproxy = namespace_update
            .map(ProcessNamespaceUpdate::snapshot)
            .map(|snapshot| snapshot.clone_for_unshare());
        if let Some(nsproxy) = &mut nsproxy {
            if flags & CLONE_NEWUTS != 0 {
                nsproxy.unshare_uts();
            }
            if flags & CLONE_NEWNET != 0 {
                nsproxy.unshare_net();
            }
            if flags & CLONE_NEWIPC != 0 {
                nsproxy.unshare_ipc();
            }
            // A new user namespace must exist before the new PID namespace is
            // bound to it, otherwise the PID namespace would capture the
            // caller's old owner.
            let new_user_ns = if flags & CLONE_NEWUSER != 0 {
                let parent = nsproxy.user_ns.clone();
                let created = Arc::new(RawSpinLock::new(UserNamespace::new_child(
                    parent,
                    thread.cred().euid,
                )?));
                Some(created)
            } else {
                None
            };
            if flags & CLONE_NEWPID != 0 {
                let owner = new_user_ns
                    .clone()
                    .unwrap_or_else(|| nsproxy.user_ns.clone());
                nsproxy.prepare_pid_ns_for_children(thread.active_pid_namespace(), owner);
            }
            if let Some(created) = new_user_ns {
                nsproxy.set_ns_user(created);
            }
            if flags & CLONE_NEWCGROUP != 0 {
                nsproxy.unshare_cgroup(thread.proc_data.cgroup_node());
            }
        }

        let want_mount_namespace = flags & CLONE_NEWNS != 0;
        let fs_context = if want_mount_namespace || flags & CLONE_FS != 0 {
            let mut fs_context = ax_fs_ng::vfs::current_fs_context().lock().clone();
            if want_mount_namespace {
                fs_context.unshare_mount_namespace()?;
            }
            Some(FsContextScope::new(fs_context))
        } else {
            None
        };

        Ok(Self {
            file_table,
            fs_context,
            nsproxy,
        })
    }

    fn commit(self, thread: &Thread, namespace_update: Option<ProcessNamespaceUpdate<'_>>) {
        let Self {
            file_table,
            fs_context,
            nsproxy,
        } = self;

        let file_table = file_table.map(crate::file::new_file_table_scope);
        if file_table.is_some() || fs_context.is_some() {
            let retired = thread.with_current_scope_mut(|scope| {
                let files = file_table.map(|replacement| {
                    core::mem::replace(FD_TABLE.scope_mut(scope).deref_mut(), replacement)
                });
                let fs =
                    fs_context.map(|replacement| FS_CONTEXT.scope_mut(scope).replace(replacement));
                (files, fs)
            });
            // Releasing files or the last filesystem reference can perform I/O.
            drop(retired);
        }
        match (nsproxy, namespace_update) {
            (Some(nsproxy), Some(update)) => update.publish(nsproxy),
            (None, None) => {}
            _ => unreachable!("namespace update token and replacement must agree"),
        }
    }
}

/// unshare(2) — disassociate parts of the process execution context.
pub fn sys_unshare(current: &crate::task::UserTaskRef, flags: usize) -> crate::StarryResult<isize> {
    if flags & !(SUPPORTED_NS_FLAGS as usize) != 0 {
        warn!("sys_unshare: unsupported flags {:#x}", flags);
        return Err(StarryError::InvalidInput);
    }
    let flags = flags as u32;
    let curr = current;
    let thread = curr.as_thread();
    let want_privileged_ns = flags & (CLONE_NEWNS | CLONE_NEWCGROUP) != 0;

    if want_privileged_ns && !thread.cred().has_cap_sys_admin() {
        return Err(StarryError::OperationNotPermitted);
    }

    // Starry currently stores namespaces per process rather than per Linux
    // task. Serialize writers while all allocation and namespace cloning occur
    // outside the short raw publication lock.
    let namespace_update =
        (flags & UNSHARE_NAMESPACE_FLAGS != 0).then(|| thread.proc_data.namespace_update());
    let prepared = PreparedUnshare::prepare(flags, thread, namespace_update.as_ref())?;
    prepared.commit(thread, namespace_update);

    Ok(0)
}

/// setns(2) — reassociate the calling thread with an existing namespace.
///
/// `fd` is a file descriptor that references a namespace (obtained by
/// opening `/proc/<pid>/ns/<type>`).  `nstype` is the expected namespace
/// type (`CLONE_NEW*`); `0` means allow any type.
///
/// # Errors
///
/// * `EBADF` — `fd` is not a valid file descriptor
/// * `EINVAL` — `fd` refers to neither a namespace nor a process, `nstype` does
///   not match the namespace type, or a multi-threaded process attempts to change PID namespace
/// * `EPERM` — insufficient privileges (e.g. user namespace restrictions)
pub fn sys_setns(
    current: &crate::task::UserTaskRef,
    fd: u32,
    nstype: u32,
) -> crate::StarryResult<isize> {
    // Linux fdget() excludes path-only handles before checking the namespace
    // type. Inspect the same open description that will be used below.
    let file_like = get_file_like(fd as i32)?;
    if file_like.open_flags() & O_PATH != 0 {
        return Err(StarryError::BadFileDescriptor);
    }
    if nstype != 0 && nstype & !SUPPORTED_SETNS_FLAGS != 0 {
        warn!("sys_setns: unsupported nstype {:#x}", nstype);
        return Err(StarryError::InvalidInput);
    }

    // Namespace descriptors and pidfds have distinct flag rules.
    if let Some(nsfd) = file_like.downcast_ref::<NsFd>() {
        return setns_via_nsfd(current, nsfd, nstype);
    }

    if let Some(pidfd) = file_like.downcast_ref::<PidFd>() {
        return setns_via_pidfd(current, pidfd, nstype);
    }

    Err(StarryError::InvalidInput)
}

/// setns via an NsFd (from `/proc/<pid>/ns/<type>`).
///
/// An NsFd always references exactly one namespace type, so `nstype`
/// must either be `0` or match the fd's type.
fn setns_via_nsfd(
    current: &crate::task::UserTaskRef,
    nsfd: &NsFd,
    nstype: u32,
) -> crate::StarryResult<isize> {
    let fd_type = nsfd.ns_type();

    if nstype != 0 && nstype != fd_type {
        warn!(
            "sys_setns: nstype {:#x} does not match fd type {:#x}",
            nstype, fd_type
        );
        return Err(StarryError::InvalidInput);
    }

    let curr = current;
    let thread = curr.as_thread();
    let proc_data = &thread.proc_data;
    if !may_join(thread) {
        return Err(StarryError::OperationNotPermitted);
    }

    // PID namespace: calling process stays in its current PID ns;
    // the target ns replaces the persistent pid_ns_for_children selection.
    // Must be single-threaded (Linux check).
    if fd_type == CLONE_NEWPID {
        let thread_count = proc_data.proc.threads().len();
        if thread_count > 1 {
            warn!(
                "sys_setns: cannot change PID namespace in multi-threaded process ({} threads)",
                thread_count
            );
            return Err(StarryError::InvalidInput);
        }
    }
    if matches!(nsfd, NsFd::User(_)) {
        let thread_count = proc_data.proc.threads().len();
        if thread_count > 1 {
            warn!(
                "sys_setns: cannot change user namespace in multi-threaded process ({} threads)",
                thread_count
            );
            return Err(crate::StarryError::OperationNotPermitted);
        }
    }

    let update = proc_data.namespace_update();
    let mut nsproxy = update.snapshot().clone_for_unshare();

    match nsfd {
        NsFd::Uts(ns) => nsproxy.set_ns_uts(ns.clone()),
        NsFd::Ipc(ns) => nsproxy.set_ns_ipc(ns.clone()),
        NsFd::Mnt(ns) => {
            join_mount_namespace(thread, ns.clone())?;
            return Ok(0);
        }
        NsFd::Pid(ns) => nsproxy.set_ns_pid(ns.clone()),
        NsFd::Net(ns) => nsproxy.set_ns_net(ns.clone()),
        NsFd::Cgroup(ns) => nsproxy.set_ns_cgroup(ns.clone()),
        NsFd::User(ns) => nsproxy.set_ns_user(ns.clone()),
    }
    update.publish(nsproxy);

    debug!(
        "sys_setns: successfully joined namespace type {:#x}",
        fd_type
    );
    Ok(0)
}

/// setns via a PidFd (from `pidfd_open(2)`).
///
/// `nstype` is a bitmask of `CLONE_NEW*` flags specifying which
/// namespaces to join from the target process.  Unlike the NsFd path,
/// this can join multiple namespaces in a single call.
fn setns_via_pidfd(
    current: &crate::task::UserTaskRef,
    pidfd: &PidFd,
    nstype: u32,
) -> crate::StarryResult<isize> {
    if nstype == 0 {
        warn!("sys_setns: nstype must be non-zero for pidfd");
        return Err(StarryError::InvalidInput);
    }
    if nstype & !SUPPORTED_SETNS_FLAGS != 0 {
        warn!("sys_setns: unsupported nstype flags {:#x}", nstype);
        return Err(StarryError::InvalidInput);
    }

    let target_proc = pidfd.process_data()?;
    let target_mnt_fs_ns = if nstype & CLONE_NEWNS != 0 {
        let task = pidfd
            .process_identity()
            .live_task()
            .ok_or(StarryError::NoSuchProcess)?;
        let fs_context = task
            .as_thread()
            .fs_context()
            .ok_or(StarryError::NoSuchProcess)?;
        Some(fs_context.lock().mount_namespace().clone())
    } else {
        None
    };
    let target_nsproxy = target_proc.namespace_snapshot();

    let curr = current;
    let thread = curr.as_thread();
    let proc_data = &thread.proc_data;
    if !may_join(thread) {
        return Err(StarryError::OperationNotPermitted);
    }

    // Check multi-threaded restrictions before making any changes.
    let thread_count = proc_data.proc.threads().len();
    if nstype & CLONE_NEWPID != 0 && thread_count > 1 {
        warn!(
            "sys_setns: cannot change PID namespace in multi-threaded process ({} threads)",
            thread_count
        );
        return Err(StarryError::InvalidInput);
    }
    if nstype & CLONE_NEWUSER != 0 && thread_count > 1 {
        warn!(
            "sys_setns: cannot change user namespace in multi-threaded process ({} threads)",
            thread_count
        );
        return Err(StarryError::OperationNotPermitted);
    }

    let update = proc_data.namespace_update();
    let mut nsproxy = update.snapshot().clone_for_unshare();

    if nstype & CLONE_NEWUTS != 0 {
        nsproxy.set_ns_uts(target_nsproxy.uts_ns.clone());
    }
    if nstype & CLONE_NEWIPC != 0 {
        nsproxy.set_ns_ipc(target_nsproxy.ipc_ns.clone());
    }
    if let Some(namespace) = target_mnt_fs_ns {
        join_mount_namespace(thread, namespace)?;
    }
    if nstype & CLONE_NEWPID != 0 {
        nsproxy.set_ns_pid(target_proc.identity().active_namespace());
    }
    if nstype & CLONE_NEWNET != 0 {
        nsproxy.set_ns_net(target_nsproxy.net_ns.clone());
    }
    if nstype & CLONE_NEWUSER != 0 {
        nsproxy.set_ns_user(target_nsproxy.user_ns.clone());
    }
    if nstype & CLONE_NEWCGROUP != 0 {
        nsproxy.set_ns_cgroup(target_nsproxy.cgroup_ns.clone());
    }
    update.publish(nsproxy);

    debug!(
        "sys_setns: successfully joined namespaces {:#x} via pidfd",
        nstype
    );
    Ok(0)
}
