//! Open-description comparison within the caller's thread group.

use alloc::sync::Arc;
use core::{cmp::Ordering, ffi::c_int, mem::size_of};

use ax_lazyinit::LazyLock;

use crate::{
    StarryError, StarryResult,
    file::{FileLike, task_file_description},
    sync::InterruptibleMutexExt,
    task::{TidNumber, UserTaskRef, get_user_task_by_number},
};

const KCMP_FILE: c_int = 0;
const KCMP_TYPES: c_int = 8;

// Keep an injective, boot-stable order without returning kernel pointer order.
// Linux uses the same XOR/odd-multiply permutation in kernel/kcmp.c.
static FILE_ORDER: LazyLock<[usize; 2]> = LazyLock::new(|| {
    let mut bytes = [0u8; size_of::<usize>() * 2];
    crate::random::random_stream().fill(&mut bytes);
    let mut first = [0u8; size_of::<usize>()];
    let mut second = first;
    first.copy_from_slice(&bytes[..size_of::<usize>()]);
    second.copy_from_slice(&bytes[size_of::<usize>()..]);
    [
        usize::from_ne_bytes(first),
        usize::from_ne_bytes(second) | 1,
    ]
});

pub fn sys_kcmp(
    current: &UserTaskRef,
    first_pid: c_int,
    second_pid: c_int,
    comparison: c_int,
    first_index: usize,
    second_index: usize,
) -> StarryResult<isize> {
    // Both task lookups precede type and fd validation, including for PID zero.
    let first = resolve_task(first_pid)?;
    let second = resolve_task(second_pid)?;
    let caller_thread = current.as_thread();
    let process = &caller_thread.proc_data;
    if !Arc::ptr_eq(process, &first.as_thread().proc_data)
        || !Arc::ptr_eq(process, &second.as_thread().proc_data)
    {
        // Cross-process READ_REALCREDS needs credential and MM namespace
        // ownership not represented by the current process model. Do not
        // substitute the attach/kill policy or grant access from nsproxy.
        return Err(StarryError::OperationNotSupported);
    }

    // Linux's ptrace read check permits inspection within one thread group.
    // Reuse exec's serialization and cancellation boundary so a sibling exec
    // can still request this blocked thread's exit before waiting for it.
    let exec_guard = process
        .exec_lock()
        .lock_interruptible(|| caller_thread.has_exit_request())
        .map_err(|_| StarryError::Interrupted)?;

    if !(0..KCMP_TYPES).contains(&comparison) {
        return Err(StarryError::InvalidInput);
    }
    if comparison != KCMP_FILE {
        return Err(StarryError::OperationNotSupported);
    }

    // Linux converts unsigned-long indices to unsigned-int file descriptors.
    let first_description = task_file_description(&first, first_index as u32);
    let second_description = task_file_description(&second, second_index as u32);
    // Both descriptions are pinned before exec may replace their tables.
    // Release even on a failed lookup before a last file reference can drop.
    drop(exec_guard);
    let first = first_description?;
    let second = second_description?;
    Ok(compare_descriptions(&first, &second))
}

fn resolve_task(pid: c_int) -> StarryResult<UserTaskRef> {
    if pid <= 0 {
        return Err(StarryError::NoSuchProcess);
    }
    get_user_task_by_number(TidNumber::try_from(pid as u32)?)
}

fn compare_descriptions(first: &Arc<dyn FileLike>, second: &Arc<dyn FileLike>) -> isize {
    let order = |description: &Arc<dyn FileLike>| {
        let address = Arc::as_ptr(description) as *const () as usize;
        ((address ^ FILE_ORDER[0]).wrapping_mul(FILE_ORDER[1])) as isize
    };
    match order(first).cmp(&order(second)) {
        Ordering::Equal => 0,
        Ordering::Less => 1,
        Ordering::Greater => 2,
    }
}
