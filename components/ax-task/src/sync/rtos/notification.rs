//! FreeRTOS-style direct-to-task 32-bit notification mailbox with `FromISR` support.

use alloc::sync::Arc;
use core::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use super::{FromIsrOutcome, RtosError, compute_higher_priority_woken};
use crate::{
    runtime::{lock::PreemptScope, task_runtime},
    sync::RawSpinLock,
    thread::{
        ThreadWakeHandle,
        current::{self, CurrentParkStart},
    },
    time::MonotonicDeadline,
};

/// Update rule applied to a [`TaskNotification`] value when notified.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NotifyAction {
    /// Mark notification pending without altering the stored value.
    NoAction,
    /// Bitwise OR the given bits into the stored notification value.
    SetBits(u32),
    /// Increment the stored notification value (wrapping on `u32::MAX`).
    Increment,
    /// Unconditionally replace the stored notification value.
    SetValueWithOverwrite(u32),
    /// Replace the stored value only if no previous notification is pending.
    SetValueWithoutOverwrite(u32),
}

struct NotifyWaiter {
    wake: ThreadWakeHandle,
    notified: AtomicBool,
    handoff_complete: AtomicBool,
}

struct TaskNotificationState {
    value: u32,
    pending: bool,
    waiter: Option<Arc<NotifyWaiter>>,
}

/// Lightweight direct-to-task 32-bit notification primitive modeled after
/// FreeRTOS task notifications (`xTaskNotify` / `xTaskNotifyWait` / `ulTaskNotifyTake`).
pub struct TaskNotification {
    state: RawSpinLock<TaskNotificationState>,
}

impl TaskNotification {
    /// Creates a new notification mailbox initialized to `0` and not pending.
    pub const fn new() -> Self {
        Self {
            state: RawSpinLock::new(TaskNotificationState {
                value: 0,
                pending: false,
                waiter: None,
            }),
        }
    }

    /// Returns the current raw 32-bit notification value without consuming pending state.
    pub fn peek_value(&self) -> u32 {
        self.state.lock_irqsave().value
    }

    /// Reports whether a notification is currently pending.
    pub fn is_pending(&self) -> bool {
        self.state.lock_irqsave().pending
    }

    /// Delivers a notification using `action` from task context.
    pub fn notify(&self, action: NotifyAction) -> Result<(), RtosError> {
        self.notify_from_isr(action).map(|_| ())
    }

    /// Delivers a notification from hard IRQ or task context without allocating or sleeping.
    pub fn notify_from_isr(&self, action: NotifyAction) -> Result<FromIsrOutcome, RtosError> {
        let _preempt = PreemptScope::enter();
        let waiter = {
            let mut state = self.state.lock_irqsave();
            match action {
                NotifyAction::NoAction => {}
                NotifyAction::SetBits(bits) => state.value |= bits,
                NotifyAction::Increment => state.value = state.value.wrapping_add(1),
                NotifyAction::SetValueWithOverwrite(val) => state.value = val,
                NotifyAction::SetValueWithoutOverwrite(val) => {
                    if state.pending {
                        return Err(RtosError::ValueNotOverwritten);
                    }
                    state.value = val;
                }
            }
            state.pending = true;
            if let Some(waiter) = state.waiter.take() {
                waiter.notified.store(true, Ordering::Release);
                Some(waiter)
            } else {
                None
            }
        };

        let Some(waiter) = waiter else {
            return Ok(FromIsrOutcome::default());
        };
        let higher_priority_woken = compute_higher_priority_woken(&waiter.wake);
        waiter.wake.wake();
        let _state = self.state.lock_irqsave();
        waiter.handoff_complete.store(true, Ordering::Release);
        drop(waiter);
        Ok(FromIsrOutcome {
            woke_waiter: true,
            higher_priority_woken,
        })
    }

    /// Waits for a notification (FreeRTOS `xTaskNotifyWait` semantics).
    ///
    /// If no notification is already pending on entry, clears `clear_on_entry`
    /// bits before sleeping. Once a notification is observed, returns the value
    /// prior to applying `clear_on_exit` and clears the pending flag.
    pub fn wait(
        &self,
        clear_on_entry: u32,
        clear_on_exit: u32,
        timeout: Option<Duration>,
    ) -> Result<u32, RtosError> {
        let deadline = match timeout {
            Some(dur) if dur.is_zero() => {
                let mut state = self.state.lock_irqsave();
                if state.pending {
                    let observed = state.value;
                    state.value &= !clear_on_exit;
                    state.pending = false;
                    return Ok(observed);
                }
                state.value &= !clear_on_entry;
                return Err(RtosError::TimedOut);
            }
            Some(dur) => Some(task_runtime::monotonic_now().deadline_after(dur)),
            None => None,
        };
        self.wait_inner(clear_on_entry, clear_on_exit, deadline)
    }

    /// Waits until a notification arrives or `deadline` expires.
    pub fn wait_until(
        &self,
        clear_on_entry: u32,
        clear_on_exit: u32,
        deadline: MonotonicDeadline,
    ) -> Result<u32, RtosError> {
        self.wait_inner(clear_on_entry, clear_on_exit, Some(deadline))
    }

    /// Waits for a non-zero notification count (FreeRTOS `ulTaskNotifyTake` semantics).
    ///
    /// Returns the count before decrementing (or zeroing when `clear_count_on_exit` is true).
    pub fn take(
        &self,
        clear_count_on_exit: bool,
        timeout: Option<Duration>,
    ) -> Result<u32, RtosError> {
        let deadline = match timeout {
            Some(dur) if dur.is_zero() => {
                let mut state = self.state.lock_irqsave();
                if state.value > 0 {
                    let count = state.value;
                    state.value = if clear_count_on_exit { 0 } else { count - 1 };
                    state.pending = state.value > 0;
                    return Ok(count);
                }
                return Err(RtosError::TimedOut);
            }
            Some(dur) => Some(task_runtime::monotonic_now().deadline_after(dur)),
            None => None,
        };
        self.take_inner(clear_count_on_exit, deadline)
    }

    fn wait_inner(
        &self,
        clear_on_entry: u32,
        clear_on_exit: u32,
        deadline: Option<MonotonicDeadline>,
    ) -> Result<u32, RtosError> {
        current::validate_blocking_context()?;
        {
            let mut state = self.state.lock_irqsave();
            if state.pending {
                let observed = state.value;
                state.value &= !clear_on_exit;
                state.pending = false;
                return Ok(observed);
            }
            state.value &= !clear_on_entry;
        }

        let wake = current::current_thread_handle()?.wake_handle();
        loop {
            if deadline.is_some_and(|dl| task_runtime::monotonic_now().reached(dl)) {
                return Err(RtosError::TimedOut);
            }
            let registration = NotifyWaiterRegistration {
                notification: self,
                waiter: Arc::new(NotifyWaiter {
                    wake: wake.clone(),
                    notified: AtomicBool::new(false),
                    handoff_complete: AtomicBool::new(false),
                }),
            };
            {
                let mut state = self.state.lock_irqsave();
                if state.pending {
                    let observed = state.value;
                    state.value &= !clear_on_exit;
                    state.pending = false;
                    return Ok(observed);
                }
                state.waiter = Some(Arc::clone(&registration.waiter));
            }
            loop {
                if deadline.is_some_and(|dl| task_runtime::monotonic_now().reached(dl)) {
                    return Err(RtosError::TimedOut);
                }
                if registration.waiter.notified.load(Ordering::Acquire) {
                    break;
                }
                let CurrentParkStart::Prepared(mut park) = current::begin_current_park()? else {
                    continue;
                };
                let ready = {
                    let state = self.state.lock_irqsave();
                    state.pending || registration.waiter.notified.load(Ordering::Acquire)
                };
                if ready {
                    park.cancel()?;
                    break;
                }
                if let Some(dl) = deadline
                    && let Err(error) = park.arm_deadline(dl)
                {
                    park.cancel()?;
                    return Err(RtosError::Task(error));
                }
                park.commit()?;
            }
            drop(registration);
            let mut state = self.state.lock_irqsave();
            if state.pending {
                let observed = state.value;
                state.value &= !clear_on_exit;
                state.pending = false;
                return Ok(observed);
            }
        }
    }

    fn take_inner(
        &self,
        clear_count_on_exit: bool,
        deadline: Option<MonotonicDeadline>,
    ) -> Result<u32, RtosError> {
        current::validate_blocking_context()?;
        {
            let mut state = self.state.lock_irqsave();
            if state.value > 0 {
                let count = state.value;
                state.value = if clear_count_on_exit { 0 } else { count - 1 };
                state.pending = state.value > 0;
                return Ok(count);
            }
        }

        let wake = current::current_thread_handle()?.wake_handle();
        loop {
            if deadline.is_some_and(|dl| task_runtime::monotonic_now().reached(dl)) {
                return Err(RtosError::TimedOut);
            }
            let registration = NotifyWaiterRegistration {
                notification: self,
                waiter: Arc::new(NotifyWaiter {
                    wake: wake.clone(),
                    notified: AtomicBool::new(false),
                    handoff_complete: AtomicBool::new(false),
                }),
            };
            {
                let mut state = self.state.lock_irqsave();
                if state.value > 0 {
                    let count = state.value;
                    state.value = if clear_count_on_exit { 0 } else { count - 1 };
                    state.pending = state.value > 0;
                    return Ok(count);
                }
                state.waiter = Some(Arc::clone(&registration.waiter));
            }
            loop {
                if deadline.is_some_and(|dl| task_runtime::monotonic_now().reached(dl)) {
                    return Err(RtosError::TimedOut);
                }
                if registration.waiter.notified.load(Ordering::Acquire) {
                    break;
                }
                let CurrentParkStart::Prepared(mut park) = current::begin_current_park()? else {
                    continue;
                };
                let ready = {
                    let state = self.state.lock_irqsave();
                    state.value > 0 || registration.waiter.notified.load(Ordering::Acquire)
                };
                if ready {
                    park.cancel()?;
                    break;
                }
                if let Some(dl) = deadline
                    && let Err(error) = park.arm_deadline(dl)
                {
                    park.cancel()?;
                    return Err(RtosError::Task(error));
                }
                park.commit()?;
            }
            drop(registration);
            let mut state = self.state.lock_irqsave();
            if state.value > 0 {
                let count = state.value;
                state.value = if clear_count_on_exit { 0 } else { count - 1 };
                state.pending = state.value > 0;
                return Ok(count);
            }
        }
    }
}

impl Default for TaskNotification {
    fn default() -> Self {
        Self::new()
    }
}

struct NotifyWaiterRegistration<'a> {
    notification: &'a TaskNotification,
    waiter: Arc<NotifyWaiter>,
}

impl Drop for NotifyWaiterRegistration<'_> {
    fn drop(&mut self) {
        loop {
            let mut state = self.notification.state.lock_irqsave();
            if let Some(current) = &state.waiter
                && Arc::ptr_eq(current, &self.waiter)
            {
                state.waiter = None;
            }
            let notified = self.waiter.notified.load(Ordering::Acquire);
            if notified && !self.waiter.handoff_complete.load(Ordering::Acquire) {
                drop(state);
                core::hint::spin_loop();
                continue;
            }
            break;
        }
    }
}
