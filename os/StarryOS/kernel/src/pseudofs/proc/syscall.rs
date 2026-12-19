//! Linux-compatible syscall snapshots for procfs readers.

use alloc::{borrow::Cow, format, sync::Arc};

use axfs_ng_vfs::{OpenAccess, VfsError, VfsResult, tree::DirectRwFsFileOps};
use starry_signal::Signo;

use super::{directory::require_proc_task, magic::check_ptrace_fscreds};
use crate::{
    sync::{InterruptibleMutexExt, Mutex},
    task::{WeakUserTaskRef, current_user_task},
};

pub(super) struct ProcSyscallFile {
    task: WeakUserTaskRef,
    line: Mutex<Option<Cow<'static, [u8]>>>,
}

impl ProcSyscallFile {
    pub(super) fn new(task: WeakUserTaskRef) -> Self {
        Self {
            task,
            line: Mutex::new(None),
        }
    }
}

impl DirectRwFsFileOps for ProcSyscallFile {
    fn open(&self, _: OpenAccess) -> VfsResult<Option<Self>> {
        Ok(Some(Self::new(self.task)))
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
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
        // Recheck even when continuing a partial read on an inherited fd.
        check_ptrace_fscreds(&current, &target).map_err(|_| VfsError::OperationNotPermitted)?;

        let mut line = self.line.lock();
        if offset == 0 || line.is_none() {
            *line = Some(match target.sample_user_trap(&current) {
                Some(trap) => {
                    let (sp, pc) = (trap.sp, trap.pc);
                    match trap.syscall {
                        Some((nr, [a0, a1, a2, a3, a4, a5])) => format!(
                            "{nr} {a0:#x} {a1:#x} {a2:#x} {a3:#x} {a4:#x} {a5:#x} {sp:#x} \
                             {pc:#x}\n"
                        )
                        .into_bytes()
                        .into(),
                        None => format!("-1 {sp:#x} {pc:#x}\n").into_bytes().into(),
                    }
                }
                None => Cow::Borrowed(b"running\n"),
            });
        }
        let Some(src) = usize::try_from(offset)
            .ok()
            .and_then(|offset| line.as_deref()?.get(offset..))
        else {
            return Ok(0);
        };
        let len = src.len().min(buf.len());
        buf[..len].copy_from_slice(&src[..len]);
        Ok(len)
    }
}
