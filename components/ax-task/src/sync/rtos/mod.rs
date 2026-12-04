//! FreeRTOS-style real-time IPC and synchronization primitives built on `ax-task`.
//!
//! All blocking primitives in this module wake blocked waiters in effective
//! scheduling-priority order (`Deadline` > `FIFO`/`RR` 99..=1 > `Fair`), with
//! FIFO tie-breaking among equal-urgency tasks. Every `*_from_isr` entry point
//! uses raw IRQ-saving locks and pre-allocated waiter state so it never sleeps,
//! never allocates, and never drops the final owning `Arc` inside hard IRQ context.

mod event_group;
#[cfg(all(test, not(miri)))]
mod loom_tests;
mod notification;
mod queue;
mod timer;

pub use event_group::{EventGroup, EventWaitMode};
pub use notification::{NotifyAction, TaskNotification};
pub use queue::{RtQueue, RtQueueError};
pub use timer::{SoftwareTimer, TimerMode};

use crate::thread::{TaskError, ThreadWakeHandle};

/// Outcome returned by `*_from_isr` operations indicating whether a woken task
/// outranks the interrupted context.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FromIsrOutcome {
    /// Whether at least one blocked task was woken by the ISR operation.
    pub woke_waiter: bool,
    /// Whether any woken waiter has strictly higher effective scheduling urgency
    /// than the interrupted task (analogous to FreeRTOS `pxHigherPriorityTaskWoken`).
    pub higher_priority_woken: bool,
}

/// Errors returned by FreeRTOS-style RTOS primitives.
#[derive(Debug, thiserror::Error)]
pub enum RtosError {
    /// The blocking wait expired before the condition or item became available.
    #[error("RTOS wait timed out")]
    TimedOut,
    /// A non-blocking operation could not proceed immediately.
    #[error("RTOS operation would block")]
    WouldBlock,
    /// The caller passed an invalid argument (for example zero capacity or mask).
    #[error("invalid RTOS argument")]
    InvalidArgument,
    /// `NotifyAction::SetValueWithoutOverwrite` found an unread notification pending.
    #[error("task notification already pending")]
    ValueNotOverwritten,
    /// The underlying scheduler rejected the caller context or park transaction.
    #[error(transparent)]
    Task(#[from] TaskError),
}

pub(crate) fn compute_higher_priority_woken(woken: &ThreadWakeHandle) -> bool {
    let woken_urgency = woken.waiter_urgency();
    match crate::thread::current::current_thread_core_arc() {
        Ok(current) => woken_urgency < current.waiter_urgency(),
        Err(_) => true,
    }
}
