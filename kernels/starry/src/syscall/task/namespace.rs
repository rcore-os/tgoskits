use alloc::sync::Arc;

use ax_fs_ng::{FS_CONTEXT, FsContextScope, exclusive_fs_context};
use linux_raw_sys::general::{
    CLONE_FILES, CLONE_FS, CLONE_NEWCGROUP, CLONE_NEWIPC, CLONE_NEWNET, CLONE_NEWNS, CLONE_NEWPID,
    CLONE_NEWUSER, CLONE_NEWUTS, O_PATH,
};

use crate::{
    StarryError,
    file::{NsFd, PidFd, PreparedFileTable, get_file_like, prepare_private_file_table},
    namespace::{NetNamespace, NetNamespaceRef, NsProxy},
    task::{Cred, ProcessNamespaceUpdate, Thread},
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

/// Resource namespace joins retain their initial-namespace administration gate.
/// Joining a user namespace additionally prepares its own credential snapshot.
fn may_join(thread: &Thread) -> bool {
    thread.cred().has_cap_sys_admin()
}

fn check_network_join(thread: &Thread, target: &NetNamespaceRef) -> crate::StarryResult<()> {
    let owner = target.lock_irqsave().user_namespace().clone();
    let cred = thread.cred();
    let cap = linux_raw_sys::general::CAP_SYS_ADMIN;
    if !cred.has_local_cap(cap) || !cred.has_cap_in(&owner, cap) {
        return Err(StarryError::OperationNotPermitted);
    }
    Ok(())
}

fn prepare_user_namespace_join(
    thread: &Thread,
    namespace: crate::namespace::UserNamespaceRef,
) -> crate::StarryResult<Arc<Cred>> {
    let credentials = thread.cred();
    if Arc::ptr_eq(credentials.user_namespace(), &namespace) {
        return Err(StarryError::InvalidInput);
    }
    // This path retains the existing initial-namespace join restriction.
    // The saved candidate cannot widen authority over initial resources.
    let _exclusive_filesystem = exclusive_fs_context()?;
    if !credentials.has_cap_in(&namespace, linux_raw_sys::general::CAP_SYS_ADMIN) {
        return Err(StarryError::OperationNotPermitted);
    }
    credentials.prepare_namespace_credentials(namespace)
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

struct PreparedUnshare {
    file_table: Option<PreparedFileTable>,
    fs_context: Option<FsContextScope>,
    nsproxy: Option<Arc<NsProxy>>,
    network: Option<NetNamespaceRef>,
    credentials: Option<Arc<Cred>>,
}

impl PreparedUnshare {
    fn prepare(
        flags: u32,
        thread: &Thread,
        namespace_update: Option<&ProcessNamespaceUpdate<'_>>,
    ) -> crate::StarryResult<Self> {
        let file_table = if flags & CLONE_FILES != 0 {
            prepare_private_file_table(None)?
        } else {
            None
        };

        let credentials = if flags & CLONE_NEWUSER != 0 {
            let context = ax_fs_ng::vfs::current_fs_context();
            let context = context.lock();
            let namespace_root = context.mount_namespace().pin_root()?;
            if !context.root_dir().ptr_eq(&namespace_root) {
                return Err(StarryError::OperationNotPermitted);
            }
            drop(context);
            Some(thread.cred().prepare_new_user_namespace()?)
        } else {
            None
        };
        if flags & (CLONE_NEWNS | CLONE_NEWCGROUP | CLONE_NEWNET) != 0
            && !credentials.as_ref().map_or_else(
                || {
                    thread
                        .cred()
                        .has_local_cap(linux_raw_sys::general::CAP_SYS_ADMIN)
                },
                |candidate| candidate.has_local_cap(linux_raw_sys::general::CAP_SYS_ADMIN),
            )
        {
            return Err(StarryError::OperationNotPermitted);
        }

        let resource_owner = credentials.as_ref().map_or_else(
            || thread.cred().user_namespace().clone(),
            |candidate| candidate.user_namespace().clone(),
        );

        let mut nsproxy = namespace_update
            .map(ProcessNamespaceUpdate::snapshot)
            .map(|snapshot| snapshot.clone_for_unshare());
        if let Some(nsproxy) = &mut nsproxy {
            if flags & CLONE_NEWUTS != 0 {
                nsproxy.unshare_uts(resource_owner.clone());
            }
            if flags & CLONE_NEWPID != 0 {
                nsproxy.prepare_pid_ns_for_children(
                    thread.active_pid_namespace(),
                    resource_owner.clone(),
                );
            }
            if flags & CLONE_NEWIPC != 0 {
                nsproxy.unshare_ipc();
            }
            if flags & CLONE_NEWCGROUP != 0 {
                nsproxy.unshare_cgroup(thread.proc_data.cgroup_node());
            }
        }

        let network =
            (flags & CLONE_NEWNET != 0).then(|| NetNamespace::create(resource_owner.clone()));
        let want_mount_namespace = flags & CLONE_NEWNS != 0;
        let fs_context = if want_mount_namespace || flags & CLONE_FS != 0 {
            let mut fs_context = ax_fs_ng::vfs::current_fs_context().lock().clone();
            if want_mount_namespace {
                crate::namespace::unshare_mount_namespace(&mut fs_context, resource_owner)?;
            }
            Some(FsContextScope::new(fs_context))
        } else {
            None
        };

        Ok(Self {
            file_table,
            fs_context,
            nsproxy: nsproxy.map(Arc::new),
            network,
            credentials,
        })
    }

    fn commit(self, thread: &Thread, namespace_update: Option<ProcessNamespaceUpdate<'_>>) {
        let Self {
            file_table,
            fs_context,
            nsproxy,
            network,
            credentials,
        } = self;

        if let Some(credentials) = credentials {
            thread.set_cred_single(credentials);
        }
        if let Some(network) = network {
            thread.set_network_namespace(network);
        }
        let retired_files = file_table
            .map(|replacement| crate::file::replace_current_file_table(thread, replacement));
        let retired_fs = fs_context.map(|replacement| {
            thread.with_current_scope_mut(|scope| FS_CONTEXT.scope_mut(scope).replace(replacement))
        });
        match (nsproxy, namespace_update) {
            (Some(nsproxy), Some(update)) => update.publish_prepared(nsproxy),
            (None, None) => {}
            _ => unreachable!("namespace update token and replacement must agree"),
        }
        // Retirement and the FsContext drop may perform I/O; neither the scope
        // guard nor the namespace writer gate should be held while releasing
        // these owners. The retired file-table owner goes through the shared
        // retirement entry: it only releases its own ownership while a sharer
        // remains, and completes the descriptor lifecycle when it was the last
        // owner of its table.
        if let Some(Some(files)) = retired_files {
            crate::file::retire_file_table_scope(files);
        }
        drop(retired_fs);
    }
}

/// unshare(2) — disassociate parts of the process execution context.
pub fn sys_unshare(current: &crate::task::UserTaskRef, flags: usize) -> crate::StarryResult<isize> {
    if flags & !(SUPPORTED_NS_FLAGS as usize) != 0 {
        warn!("sys_unshare: unsupported flags {:#x}", flags);
        return Err(StarryError::InvalidInput);
    }
    let mut flags = flags as u32;
    let curr = current;
    let thread = curr.as_thread();
    if flags & CLONE_NEWUSER != 0 {
        if thread.proc_data.proc.threads().len() > 1 {
            return Err(StarryError::InvalidInput);
        }
        // Linux NEWUSER also unshares the caller's filesystem context.
        flags |= CLONE_FS;
    }

    // Serialize process-wide writers while allocation and namespace cloning occur
    // outside the short raw publication lock.
    let namespace_update = (flags & (UNSHARE_NAMESPACE_FLAGS & !CLONE_NEWNET) != 0)
        .then(|| thread.proc_data.namespace_update());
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
    if let NsFd::Net(network) = nsfd {
        check_network_join(thread, network)?;
        thread.set_network_namespace(network.clone());
        return Ok(0);
    }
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
    let credentials = if let NsFd::User(namespace) = nsfd {
        Some(prepare_user_namespace_join(thread, namespace.clone())?)
    } else {
        None
    };

    match nsfd {
        NsFd::Uts(ns) => nsproxy.set_ns_uts(ns.clone()),
        NsFd::Ipc(ns) => nsproxy.set_ns_ipc(ns.clone()),
        NsFd::Mnt(ns) => {
            join_mount_namespace(thread, ns.clone())?;
            return Ok(0);
        }
        NsFd::Pid(ns) => nsproxy.set_ns_pid(ns.clone()),
        NsFd::Net(_) => unreachable!("network membership handled above"),
        NsFd::Cgroup(ns) => nsproxy.set_ns_cgroup(ns.clone()),
        NsFd::User(_) => {}
    }
    update.publish(nsproxy);
    if let Some(credentials) = credentials {
        thread.set_cred_single(credentials);
    }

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
    let target_network = if nstype & CLONE_NEWNET != 0 {
        let task = pidfd
            .process_identity()
            .live_task()
            .ok_or(StarryError::NoSuchProcess)?;
        let target = task.as_thread().network_namespace();
        check_network_join(thread, &target)?;
        if nstype == CLONE_NEWNET {
            thread.set_network_namespace(target);
            return Ok(0);
        }
        Some(target)
    } else {
        None
    };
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
    let credentials = if nstype & CLONE_NEWUSER != 0 {
        let target = target_proc
            .identity()
            .live_task()
            .ok_or(StarryError::NoSuchProcess)?;
        Some(prepare_user_namespace_join(
            thread,
            target.as_thread().cred().user_namespace().clone(),
        )?)
    } else {
        None
    };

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
    if let Some(network) = target_network {
        thread.set_network_namespace(network);
    }
    if nstype & CLONE_NEWCGROUP != 0 {
        nsproxy.set_ns_cgroup(target_nsproxy.cgroup_ns.clone());
    }
    update.publish(nsproxy);
    if let Some(credentials) = credentials {
        thread.set_cred_single(credentials);
    }

    debug!(
        "sys_setns: successfully joined namespaces {:#x} via pidfd",
        nstype
    );
    Ok(0)
}
