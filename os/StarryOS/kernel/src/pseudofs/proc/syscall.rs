//! Linux-compatible `/proc/<pid>/syscall` snapshots backed by [`SeqObject`].
//!
//! # Security & Cached-Record Contract
//!
//! This endpoint intentionally enforces a stricter authorization contract than
//! Linux's generic `seq_file` buffer for shared/inherited file descriptors:
//!
//! - Every fresh snapshot binds the cached [`SeqRecord`] to the exact
//!   [`PtraceTargetContext`] (target thread identity, immutable `Arc<Cred>`,
//!   `dumpable`, and exec image `Arc` identity) observed under `exec_lock` at
//!   authorization time, and verifies that the target security context did not
//!   change while sampling registers.
//! - Contiguous tail reads (`offset == read_pos`) sharing the same open file
//!   description (e.g. via `dup`/`fork`) reuse the cached record ONLY while
//!   the target is still alive, the current reader still passes
//!   `PTRACE_MODE_ATTACH_FSCREDS`, and the target's security context matches
//!   the record's generation context.
//! - If authorization fails or the target's security context changed (such as
//!   an `execve`, credential update, or `dumpable` transition), [`SeqObject`]
//!   discards the entire cached record and rejects non-zero continuation reads
//!   (never serving stale bytes or splicing old and new snapshots). Callers
//!   must seek back to offset `0` (or `pread` at `0`) to capture a fresh
//!   authorized snapshot for the new security context.

use alloc::{borrow::Cow, format, sync::Arc};

use axfs_ng_vfs::{
    VfsError, VfsResult,
    tree::{DirectRwFsFileOps, SeqErrorAction, SeqFileOps, SeqObject, SeqRecord},
};
use starry_signal::Signo;

use super::directory::require_proc_task;
use crate::task::{
    PtraceAccessMode, PtraceTargetContext, UserTaskRef, UserTrapSnapshot, WeakUserTaskRef,
    current_user_task, ptrace_authorize_context,
};

/// Creates the per-open-description sequential file backing
/// `/proc/<pid>/syscall` and `/proc/<pid>/task/<tid>/syscall`.
pub(super) fn proc_syscall_seq(task: WeakUserTaskRef) -> impl DirectRwFsFileOps {
    SeqObject::from_ops(ProcSyscallOps { task })
}

struct ProcSyscallOps {
    task: WeakUserTaskRef,
}

impl SeqFileOps for ProcSyscallOps {
    type Validation = PtraceTargetContext;

    /// Captures a fresh authorized snapshot: locates the exact target under
    /// `exec_lock`, authorizes `PTRACE_MODE_ATTACH_FSCREDS`, samples registers
    /// with bounded stability retries, and binds the formatted record to the
    /// verified [`PtraceTargetContext`].
    fn read_record(&self) -> VfsResult<SeqRecord<PtraceTargetContext>> {
        self.with_authorized_target(|current, target, ctx| {
            let (trap, verified_ctx) = sample_stable_user_trap(current, target, ctx)?;
            Ok(SeqRecord::with_validation(
                format_user_trap(trap),
                verified_ctx,
            ))
        })?
    }

    /// Re-verifies target liveness, current `PTRACE_MODE_ATTACH_FSCREDS`
    /// authorization, and exact security-context stability against the
    /// generation-time [`PtraceTargetContext`] bound to the cached record.
    fn validate_record(&self, cached_ctx: &PtraceTargetContext) -> VfsResult<()> {
        self.with_authorized_target(|_current, _target, current_ctx| {
            if cached_ctx.same_security_context(&current_ctx) {
                Ok(())
            } else {
                Err(VfsError::OperationNotPermitted)
            }
        })?
    }

    /// Keeps signal interruption and bounded sampling retries retryable while
    /// invalidating cached records on authorization denial, target exit, or
    /// security-context mismatch.
    fn classify_error(&self, err: VfsError) -> SeqErrorAction {
        match err {
            VfsError::Interrupted | VfsError::WouldBlock => SeqErrorAction::Retry,
            _ => SeqErrorAction::Invalidate,
        }
    }
}

impl ProcSyscallOps {
    fn with_authorized_target<R>(
        &self,
        f: impl FnOnce(&UserTaskRef, &UserTaskRef, PtraceTargetContext) -> R,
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
        let ctx = ptrace_authorize_context(&current, &target, PtraceAccessMode::AttachFs)
            .ok_or(VfsError::OperationNotPermitted)?;
        Ok(f(&current, &target, ctx))
    }
}

fn sample_stable_user_trap(
    current: &UserTaskRef,
    target: &UserTaskRef,
    mut ctx: PtraceTargetContext,
) -> VfsResult<(Option<UserTrapSnapshot>, PtraceTargetContext)> {
    const MAX_STABLE_SAMPLE_ATTEMPTS: usize = 8;
    for attempt in 0..MAX_STABLE_SAMPLE_ATTEMPTS {
        let trap = target.sample_user_trap(current);
        let after = PtraceTargetContext::capture(target);
        if ctx.same_security_context(&after) {
            return Ok((trap, ctx));
        }
        // Target credentials, dumpable, or exec image changed while sampling
        // registers. Discard this sample and re-authorize against the newly
        // observed state before retrying so a snapshot is never paired with a
        // different security context.
        if attempt + 1 == MAX_STABLE_SAMPLE_ATTEMPTS {
            break;
        }
        ctx = ptrace_authorize_context(current, target, PtraceAccessMode::AttachFs)
            .ok_or(VfsError::OperationNotPermitted)?;
    }
    Err(VfsError::WouldBlock)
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
