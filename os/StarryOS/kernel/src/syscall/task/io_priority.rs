//! Linux I/O priority selection and authorization over stable PID generations.

use alloc::{collections::BTreeSet, sync::Arc, vec, vec::Vec};

use linux_raw_sys::general::{CAP_SYS_ADMIN, CAP_SYS_NICE};

use crate::{
    StarryError, StarryResult,
    task::{
        Cred, IoPriority, IoPriorityTarget, PgidNumber, PidIdentity, PidNumber, PidView,
        ROOT_PID_NS, UserTaskRef,
    },
};

#[derive(Clone, Copy)]
enum Selector {
    Thread,
    Group,
    User,
}

impl Selector {
    fn parse(which: i32) -> StarryResult<Self> {
        match which {
            1 => Ok(Self::Thread),
            2 => Ok(Self::Group),
            3 => Ok(Self::User),
            _ => Err(StarryError::InvalidInput),
        }
    }
}

fn require_initial(initial: bool) -> StarryResult<()> {
    if initial {
        Ok(())
    } else {
        Err(StarryError::OperationNotSupported)
    }
}

fn targets(
    current: &UserTaskRef,
    selector: Selector,
    who: i32,
    setting: bool,
) -> StarryResult<Vec<IoPriorityTarget>> {
    let thread = current.as_thread();
    require_initial(thread.proc_data.namespace_snapshot().in_initial_user_ns())?;
    let namespace = thread.active_pid_namespace();
    let view = PidView::new(namespace.clone());
    let identities: Vec<Arc<PidIdentity>> = match selector {
        Selector::Thread => {
            let identity = if who == 0 {
                thread.pid_identity()
            } else {
                let number = u32::try_from(who)
                    .ok()
                    .and_then(PidNumber::new)
                    .ok_or(StarryError::NoSuchProcess)?;
                view.resolve_identity(number)?
            };
            vec![identity]
        }
        Selector::Group => {
            let group = if who == 0 {
                thread.proc_data.proc.group()
            } else {
                let number = u32::try_from(who)
                    .ok()
                    .and_then(PidNumber::new)
                    .ok_or(StarryError::NoSuchProcess)?;
                view.resolve_group(PgidNumber::from(number))?
            };
            // PGRP walks the actual group, including ancestors invisible in
            // the caller's PID namespace. USER alone uses visible tasks below.
            let members: BTreeSet<_> = group
                .processes()
                .into_iter()
                .map(|process| process.identity().id())
                .collect();
            // Pin generations through the existing root PID index, including
            // retired leaders. Take independent snapshots: holding the thread
            // group lock across PID lookup would invert clone's publication
            // gate -> thread group order. This control path scans all tasks.
            ROOT_PID_NS
                .published_members()
                .into_iter()
                .filter(|identity| {
                    identity
                        .thread_pidfd_process_identity()
                        .is_ok_and(|process| members.contains(&process.id()))
                })
                .collect()
        }
        Selector::User => namespace.published_members(),
    };
    let uid = if matches!(selector, Selector::User) {
        if who == -1 {
            return Err(StarryError::NoSuchProcess);
        }
        // Linux 7.1 set filters make_kuid(who), whereas get filters current_user
        // for zero. Keep this observable asymmetry rather than normalizing it.
        Some(if who == 0 && !setting {
            thread.cred().uid
        } else {
            who as u32
        })
    } else {
        None
    };
    let selected: Vec<_> = identities
        .into_iter()
        .filter_map(|identity| identity.io_priority_target())
        .filter(|target| uid.is_none_or(|uid| target.cred().uid == uid))
        .collect();
    if selected.is_empty() {
        Err(StarryError::NoSuchProcess)
    } else {
        Ok(selected)
    }
}

fn check_permission(caller: &Cred, target: &Cred) -> StarryResult<()> {
    let privileged = caller.has_cap(CAP_SYS_NICE);
    if target.uid != caller.uid && target.uid != caller.euid && !privileged {
        return Err(StarryError::OperationNotPermitted);
    }
    if target.cap_permitted & !caller.cap_permitted != 0 && !privileged {
        return Err(StarryError::OperationNotPermitted);
    }
    Ok(())
}

pub fn sys_ioprio_set(
    current: &UserTaskRef,
    which: i32,
    who: i32,
    raw: i32,
) -> StarryResult<isize> {
    let priority = IoPriority::parse(raw)?;
    let thread = current.as_thread();
    let cred = thread.cred();
    // Class/capability validation precedes selector and target lookup in Linux.
    if priority.is_realtime()
        && !(thread.proc_data.namespace_snapshot().in_initial_user_ns()
            && (cred.has_cap(CAP_SYS_ADMIN) || cred.has_cap(CAP_SYS_NICE)))
    {
        return Err(StarryError::OperationNotPermitted);
    }
    let selector = Selector::parse(which)?;
    for target in targets(current, selector, who, true)? {
        require_initial(target.in_initial_user_ns())?;
        check_permission(&cred, &target.cred())?;
        // Check and commit each member in order: an unauthorized later member
        // must not roll back or preclude an already committed authorized prefix.
        target.set(priority)?;
    }
    Ok(0)
}

pub fn sys_ioprio_get(current: &UserTaskRef, which: i32, who: i32) -> StarryResult<isize> {
    let selector = Selector::parse(which)?;
    let mut best = None;
    for target in targets(current, selector, who, false)? {
        require_initial(target.in_initial_user_ns())?;
        let priority = if matches!(selector, Selector::Thread) {
            target.raw()
        } else {
            target.effective()
        }
        .raw();
        best = Some(best.map_or(priority, |old: u16| old.min(priority)));
    }
    best.map(|priority| priority as isize)
        .ok_or(StarryError::NoSuchProcess)
}
