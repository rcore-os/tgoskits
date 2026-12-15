//! Task entry points for the FreeRTOS C ABI profile.

use alloc::{boxed::Box, string::String};
use core::{
    ffi::{CStr, c_char, c_void},
    mem::size_of,
};

use ax_runtime::task::{
    runtime::RuntimeStatus,
    sched::{RtPriority, SchedulePolicy},
    thread::{TaskError, ThreadHandle, current},
};

use super::{BaseType, PD_FAIL, PD_PASS, TICK_NANOS, TickType, UBaseType, tick_deadline};

const STACK_ALIGNMENT: usize = 16;
const ERR_COULD_NOT_ALLOCATE_REQUIRED_MEMORY: BaseType = -1;

type TaskFunction = unsafe extern "C" fn(*mut c_void);

struct TaskEntry {
    function: TaskFunction,
    parameter: *mut c_void,
}

// SAFETY: this one-shot closure transfers the function and pointer together.
// The creator guarantees the callback can run in another task and that any
// data it accesses outlives that access and is properly synchronized.
unsafe impl Send for TaskEntry {}

impl TaskEntry {
    /// # Safety
    /// The function and parameter must satisfy the `task_create` callback contract.
    unsafe fn run(self) {
        // SAFETY: this is the original function and provenance-preserving pointer
        // supplied by the creator for this invocation in the new task.
        unsafe { (self.function)(self.parameter) };
    }
}

/// Creates a task and, if requested, publishes one owning handle before the
/// task becomes runnable. A null output pointer creates a detached task.
/// Invalid inputs or context return `pdFAIL`; resource exhaustion returns
/// `errCOULD_NOT_ALLOCATE_REQUIRED_MEMORY`. Failure leaves the output untouched.
///
/// # Safety
/// - A non-null `function` must be callable with the C `void (*)(void *)` ABI.
///   It runs once in the new task and may return, but must not unwind or jump
///   across the Rust trampoline. The caller must keep the callable code and all
///   data accessed through `parameter` valid and synchronized for the callback's
///   accesses, including in detached tasks, and provide enough stack for the
///   callback and its callees. A null `parameter` is passed unchanged and is
///   valid only if the callback accepts it. Rust does not own that data.
/// - A non-null `name` must be a NUL-terminated byte string readable through
///   the terminator within one allocation, with the terminating NUL less than
///   `isize::MAX` bytes away. It must not be mutated during the call. A null
///   name denotes an unnamed task.
/// - A non-null `created_task` must be aligned and writable for one `TaskHandle_t`.
///   It need not be initialized, but the caller must exclude conflicting accesses
///   during publication and must not overwrite an existing owning handle. The
///   returned handle must be released with `xArceosTaskJoinAndDelete`.
#[unsafe(export_name = "xTaskCreate")]
pub unsafe extern "C" fn task_create(
    function: Option<TaskFunction>,
    name: *const c_char,
    stack_depth: u32,
    parameter: *mut c_void,
    priority: UBaseType,
    created_task: *mut *mut c_void,
) -> BaseType {
    let Some(function) = function else {
        return PD_FAIL;
    };
    let Some(stack_size) = stack_size(stack_depth) else {
        return PD_FAIL;
    };
    let policy = if priority == 0 {
        SchedulePolicy::default()
    } else if let Some(priority) = u8::try_from(priority)
        .ok()
        .and_then(|p| RtPriority::new(p).ok())
    {
        SchedulePolicy::fifo(priority)
    } else {
        return PD_FAIL;
    };
    if current::validate_blocking_context().is_err() {
        return PD_FAIL;
    }

    let mut task_name = String::new();
    if !name.is_null() {
        // SAFETY: the caller supplies immutable, readable bytes through the NUL
        // in one allocation, and this borrow is used only to copy the name.
        let bytes = unsafe { CStr::from_ptr(name) }.to_bytes();
        for chunk in bytes.utf8_chunks() {
            let valid = chunk.valid();
            let replacement = if chunk.invalid().is_empty() {
                ""
            } else {
                "�"
            };
            if task_name
                .try_reserve(valid.len() + replacement.len())
                .is_err()
            {
                return ERR_COULD_NOT_ALLOCATE_REQUIRED_MEMORY;
            }
            task_name.push_str(valid);
            task_name.push_str(replacement);
        }
    }

    let entry = TaskEntry {
        function,
        parameter,
    };
    let prepared = ax_runtime::thread::builder(task_name)
        .stack_size(stack_size)
        .stack_alignment(STACK_ALIGNMENT)
        .policy(policy)
        // SAFETY: the creator transfers the callback and its context for one
        // scheduler invocation. The move captures the complete TaskEntry.
        .prepare(move || unsafe { entry.run() });
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(error) => return creation_error(error),
    };
    let owning_handle = if created_task.is_null() {
        None
    } else {
        match Box::try_new(prepared.thread_handle()) {
            Ok(record) => Some(record),
            Err(_) => return ERR_COULD_NOT_ALLOCATE_REQUIRED_MEMORY,
        }
    };
    let staged = match prepared.stage() {
        Ok(staged) => staged,
        Err(error) => return creation_error(error),
    };
    if let Some(record) = owning_handle {
        let handle = Box::into_raw(record).cast::<c_void>();
        // SAFETY: the caller supplied an aligned, writable output slot with
        // no conflicting accesses. This write transfers the unique C ownership.
        unsafe { created_task.write(handle) };
    }
    staged.activate().detach();
    PD_PASS
}

/// Yields for zero ticks or blocks until one tick-aligned deadline otherwise.
/// This is only callable from an ordinary task context that can schedule and block.
#[unsafe(export_name = "vTaskDelay")]
pub extern "C" fn task_delay(ticks: TickType) {
    if ticks == 0 {
        crate::thread::yield_now();
    } else {
        current::validate_blocking_context().expect("vTaskDelay requires a blocking task context");
        current::sleep_until(tick_deadline(ticks));
    }
}

/// Returns the elapsed monotonic 1000 Hz ticks modulo 2^32.
#[unsafe(export_name = "xTaskGetTickCount")]
pub extern "C" fn task_get_tick_count() -> TickType {
    (ax_runtime::hal::time::monotonic_time_nanos() / TICK_NANOS) as TickType
}

/// Waits for a task to exit and consumes the unique owning handle on `pdPASS`.
/// Returns `pdFAIL` without consuming on null, self-join or a failed checked wait.
/// Physical reclamation may be deferred to the native scheduler's reaper.
///
/// # Safety
/// A non-null `handle` must be a live owning pointer returned by `xTaskCreate`.
/// The caller must own it uniquely and synchronize with all other tasks and IRQ
/// users before joining. No one may use a copy after successful consumption.
#[unsafe(export_name = "xArceosTaskJoinAndDelete")]
pub unsafe extern "C" fn task_join_and_delete(handle: *mut c_void) -> BaseType {
    if handle.is_null() {
        return PD_FAIL;
    }
    let handle = handle.cast::<ThreadHandle>();
    // SAFETY: this is the live, aligned Box allocation from task creation. The
    // caller owns it and excludes concurrent consumption for the whole call.
    // The borrowed wait checks self-join and blocking context without consuming it.
    if unsafe { &*handle }.wait().is_err() {
        return PD_FAIL;
    }
    // SAFETY: the borrowed wait is over. The caller transferred this exact
    // allocation to us on success and no other context can release or access it.
    let handle = unsafe { Box::from_raw(handle) };
    // Completion is irreversible and we still run in the checked task context.
    // Native join either reaps now or hands busy/off-CPU cleanup to the reaper.
    handle
        .join()
        .expect("waited FreeRTOS task must be joinable");
    PD_PASS
}

fn stack_size(stack_depth: u32) -> Option<usize> {
    let bytes = usize::try_from(stack_depth)
        .ok()?
        .checked_mul(size_of::<usize>())?;
    if bytes == 0 {
        return None;
    }
    // Keep the native runtime's stack allowance for the trampoline and kernel
    // paths. The heap-stack backend uses base + size directly as the stack top.
    bytes
        .max(ax_runtime::thread::default_task_stack_size())
        .checked_next_multiple_of(STACK_ALIGNMENT)
}

fn creation_error(error: TaskError) -> BaseType {
    match error {
        TaskError::ThreadCapacity => ERR_COULD_NOT_ALLOCATE_REQUIRED_MEMORY,
        TaskError::RuntimeFailure(status) if status == RuntimeStatus::NoMemory as u32 => {
            ERR_COULD_NOT_ALLOCATE_REQUIRED_MEMORY
        }
        _ => PD_FAIL,
    }
}
