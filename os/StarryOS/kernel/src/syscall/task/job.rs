use crate::{
    StarryError, StarryResult,
    task::{PgidNumber, PidView, Process, TgidNumber, UserTaskRef},
};

enum JobProcessSelector {
    Current,
    Process(TgidNumber),
}

impl TryFrom<u32> for JobProcessSelector {
    type Error = StarryError;

    fn try_from(pid: u32) -> Result<Self, Self::Error> {
        if pid == 0 {
            Ok(Self::Current)
        } else {
            Ok(Self::Process(TgidNumber::try_from(pid)?))
        }
    }
}

impl JobProcessSelector {
    fn resolve(self, current: &UserTaskRef) -> StarryResult<alloc::sync::Arc<Process>> {
        match self {
            Self::Current => Ok(current.as_thread().proc_data.proc.clone()),
            Self::Process(tgid) => Ok(current_view(current).resolve_process(tgid)?.process()),
        }
    }
}

fn current_view(current: &UserTaskRef) -> PidView {
    PidView::new(current.as_thread().active_pid_namespace())
}

pub fn sys_getsid(current: &UserTaskRef, pid: u32) -> StarryResult<isize> {
    let session = JobProcessSelector::try_from(pid)?
        .resolve(current)?
        .group()
        .session();
    let view = current_view(current);
    let number = view
        .visible_session_number(&session.identity())
        .ok_or(StarryError::NoSuchProcess)?;
    let resolved = view.resolve_session(number)?;
    debug_assert!(alloc::sync::Arc::ptr_eq(&resolved, &session));
    Ok(number.get() as _)
}

pub fn sys_setsid(current: &UserTaskRef) -> StarryResult<isize> {
    let proc = &current.as_thread().proc_data.proc;
    if proc.identity().process_group().is_some() {
        return Err(StarryError::OperationNotPermitted);
    }

    let (session, _group) = proc
        .create_session()
        .ok_or(StarryError::OperationNotPermitted)?;
    // Linux clears signal->tty when a process successfully creates a new
    // session; the previous session's terminal relationship remains owned by
    // that session until its last member leaves or explicitly detaches it.
    current.as_thread().proc_data.clear_controlling_terminal();
    Ok(current_view(current)
        .visible_session_number(&session.identity())
        .expect("new session is visible to its creator")
        .get() as _)
}

pub fn sys_getpgid(current: &UserTaskRef, pid: u32) -> StarryResult<isize> {
    let group = JobProcessSelector::try_from(pid)?.resolve(current)?.group();
    Ok(current_view(current)
        .visible_group_number(&group.identity())
        .ok_or(StarryError::NoSuchProcess)?
        .get() as _)
}

#[cfg(target_arch = "x86_64")]
pub fn sys_getpgrp(current: &UserTaskRef) -> StarryResult<isize> {
    let group = current.as_thread().proc_data.proc.group();
    Ok(current_view(current)
        .visible_group_number(&group.identity())
        .expect("current process group is visible in its active PID namespace")
        .get() as _)
}

pub fn sys_setpgid(
    current: &crate::task::UserTaskRef,
    pid: i32,
    pgid: i32,
) -> crate::StarryResult<isize> {
    if pid < 0 || pgid < 0 {
        return Err(StarryError::InvalidInput);
    }
    let target = JobProcessSelector::try_from(pid as u32)?;
    let group = (pgid != 0)
        .then(|| PgidNumber::try_from(pgid as u32))
        .transpose()?;

    let proc = target.resolve(current)?;
    let caller_proc = &current.as_thread().proc_data.proc;
    let is_self = alloc::sync::Arc::ptr_eq(&proc, caller_proc);
    if !is_self {
        let is_direct_child = proc
            .parent()
            .is_some_and(|parent| alloc::sync::Arc::ptr_eq(&parent, caller_proc));
        if !is_direct_child {
            return Err(StarryError::NoSuchProcess);
        }
        if !alloc::sync::Arc::ptr_eq(&proc.group().session(), &caller_proc.group().session()) {
            return Err(StarryError::OperationNotPermitted);
        }
        if proc.did_exec() {
            return Err(StarryError::PermissionDenied);
        }
    }
    // Linux setpgid(): a session leader keeps the group it leads.
    if proc.group().session().sid().pid_number() == proc.pid().pid_number() {
        return Err(StarryError::OperationNotPermitted);
    }
    let proc_number = current_view(current)
        .visible_process_number(&proc.identity())
        .ok_or(StarryError::NoSuchProcess)?
        .get();

    match group {
        None => {
            let _ = proc.create_group();
        }
        Some(pgid) if pgid.get() == proc_number => {
            let _ = proc.create_group();
        }
        Some(pgid) => {
            // POSIX: looking up a non-existent target pgid yields EPERM,
            // not ESRCH (which is reserved for pid lookup failures).
            let group = current_view(current)
                .resolve_group(pgid)
                .map_err(|_| StarryError::OperationNotPermitted)?;
            if !proc.move_to_group(&group) {
                return Err(StarryError::OperationNotPermitted);
            }
        }
    }

    Ok(0)
}

// TODO: job control
