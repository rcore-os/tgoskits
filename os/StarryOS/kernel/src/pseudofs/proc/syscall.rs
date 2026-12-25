//! Linux-compatible `/proc/<pid>/syscall` snapshots backed by [`SeqObject`].

use alloc::{borrow::Cow, format, sync::Arc};

use axfs_ng_vfs::{
    VfsError, VfsResult,
    tree::{SeqFileOps, SeqObject},
};
use starry_signal::Signo;

use super::directory::require_proc_task;
use crate::task::{
    PtraceAccessMode, UserTaskRef, UserTrapSnapshot, WeakUserTaskRef, current_user_task,
    ptrace_may_access,
};

struct ProcSyscallOps {
    task: WeakUserTaskRef,
}

impl ProcSyscallOps {
    fn with_authorized_target<R>(
        &self,
        f: impl FnOnce(&UserTaskRef, &UserTaskRef) -> R,
    ) -> VfsResult<R> {
        let target = require_proc_task(&self.task)?;
        let current = current_user_task();
        let reader = current.as_thread();
        let target_proc = &target.as_thread().proc_data;
        // Serialize authorization and sampling against a foreign exec. The
        // same thread group is always allowed, and exec may be reaping it.
        let _exec_guard = if Arc::ptr_eq(&reader.proc_data, target_proc) {
            None
        } else {
            Some(
                target_proc
                    .exec_lock()
                    .lock_interruptible(|| {
                        reader.has_exit_request() || reader.signal().pending().has(Signo::SIGKILL)
                    })
                    .map_err(|_| VfsError::Interrupted)?,
            )
        };
        if !ptrace_may_access(&current, &target, PtraceAccessMode::AttachFs) {
            return Err(VfsError::OperationNotPermitted);
        }
        Ok(f(&current, &target))
    }
}

fn format_user_trap(trap: Option<UserTrapSnapshot>) -> Cow<'static, [u8]> {
    match trap {
        Some(trap) => {
            let (sp, pc) = (trap.sp, trap.pc);
            match trap.syscall {
                Some((nr, [a0, a1, a2, a3, a4, a5])) => format!(
                    "{nr} {a0:#x} {a1:#x} {a2:#x} {a3:#x} {a4:#x} {a5:#x} {sp:#x} {pc:#x}\n"
                )
                .into_bytes()
                .into(),
                None => format!("-1 {sp:#x} {pc:#x}\n").into_bytes().into(),
            }
        }
        None => Cow::Borrowed(b"running\n"),
    }
}

impl SeqFileOps for ProcSyscallOps {
    /// Rechecks `PTRACE_MODE_ATTACH_FSCREDS` even when continuing a cached tail
    /// read. This is intentionally stricter than Linux's `seq_file` buffer so
    /// an inherited fd whose reader dropped privileges cannot read the rest of
    /// an already-cached register snapshot.
    fn authorize_cached(&self) -> VfsResult<()> {
        self.with_authorized_target(|_, _| ())
    }

    fn read_all(&self) -> VfsResult<Cow<'static, [u8]>> {
        self.with_authorized_target(|current, target| {
            format_user_trap(target.sample_user_trap(current))
        })
    }
}

pub(super) fn proc_syscall_seq(task: WeakUserTaskRef) -> SeqObject {
    SeqObject::new(ProcSyscallOps { task })
}
