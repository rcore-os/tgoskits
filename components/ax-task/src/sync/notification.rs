//! Single-receiver direct task notification supporting value, bitmask, and counting modes.

use alloc::sync::Arc;

use super::{
    RawSpinLock, WaitOrder,
    wait::{WaitRegistration, WaitSet},
};
use crate::{
    runtime::{context::runtime_task_system, task_runtime},
    thread::{
        TaskError,
        current::{self, CurrentParkStart},
    },
    time::MonotonicDeadline,
};

/// Update rule applied by [`TaskNotification::notify`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NotifyAction {
    /// Mark pending without modifying the stored 32-bit value.
    NoAction,
    /// Bitwise-OR `bits` into the stored value and mark pending.
    SetBits(u32),
    /// Wrapping-increment the stored value by 1 and mark pending.
    Increment,
    /// Unconditionally replace the stored value and mark pending.
    SetValueWithOverwrite(u32),
    /// Replace the stored value only when no notification is already pending.
    SetValueWithoutOverwrite(u32),
}

/// Failure returned by [`TaskNotification`] operations.
#[derive(Debug, Clone, Copy, Eq, PartialEq, thiserror::Error)]
pub enum NotificationError {
    /// `SetValueWithoutOverwrite` observed an already pending notification.
    #[error("task notification is already pending")]
    AlreadyPending,
    /// Another task is already waiting on this single-receiver notification.
    #[error("task notification already has an active waiter")]
    WaiterBusy,
    /// The interruption predicate won cancellation before notification arrival.
    #[error("task notification wait interrupted")]
    Interrupted,
    /// The absolute deadline expired before notification arrival.
    #[error("task notification wait timed out")]
    TimedOut,
    /// The scheduler rejected the caller's context or park transaction.
    #[error(transparent)]
    Task(#[from] TaskError),
}

/// A single-receiver 32-bit direct task notification.
///
/// Pending status is tracked separately from the 32-bit value so notifying with
/// `0` is distinguishable from timeout or no pending notification. All boolean,
/// counting, bitmask, and value notification patterns share this single state.
///
/// [`Self::notify`] is safe from both task and hard-IRQ contexts without heap
/// allocation or final `Arc` reclamation inside hard IRQ.
pub struct TaskNotification {
    state: RawSpinLock<NotificationState>,
    waiter: WaitSet,
}

struct NotificationState {
    value: u32,
    pending: bool,
    waiter_busy: bool,
    queued: bool,
}

#[derive(Clone, Copy)]
enum ConsumeMode {
    Wait {
        bits_to_clear_on_entry: u32,
        bits_to_clear_on_exit: u32,
    },
    Take {
        clear_count_on_exit: bool,
    },
}

impl NotificationState {
    const fn new() -> Self {
        Self {
            value: 0,
            pending: false,
            waiter_busy: false,
            queued: false,
        }
    }

    fn apply_action(&mut self, action: NotifyAction) -> Result<(), NotificationError> {
        match action {
            NotifyAction::NoAction => {
                self.pending = true;
            }
            NotifyAction::SetBits(bits) => {
                self.value |= bits;
                self.pending = true;
            }
            NotifyAction::Increment => {
                self.value = self.value.wrapping_add(1);
                self.pending = true;
            }
            NotifyAction::SetValueWithOverwrite(value) => {
                self.value = value;
                self.pending = true;
            }
            NotifyAction::SetValueWithoutOverwrite(value) => {
                if self.pending {
                    return Err(NotificationError::AlreadyPending);
                }
                self.value = value;
                self.pending = true;
            }
        }
        Ok(())
    }

    fn try_consume(&mut self, mode: ConsumeMode) -> Option<u32> {
        match mode {
            ConsumeMode::Wait {
                bits_to_clear_on_exit,
                ..
            } => {
                if !self.pending {
                    return None;
                }
                let observed = self.value;
                self.value &= !bits_to_clear_on_exit;
                self.pending = false;
                Some(observed)
            }
            ConsumeMode::Take {
                clear_count_on_exit,
            } => {
                if self.value == 0 {
                    return None;
                }
                let observed = self.value;
                if clear_count_on_exit {
                    self.value = 0;
                    self.pending = false;
                } else {
                    self.value -= 1;
                    self.pending = self.value > 0;
                }
                Some(observed)
            }
        }
    }

    fn apply_entry_clear(&mut self, mode: ConsumeMode) {
        if let ConsumeMode::Wait {
            bits_to_clear_on_entry,
            ..
        } = mode
            && !self.pending
        {
            self.value &= !bits_to_clear_on_entry;
        }
    }

    fn cancel_queued(&mut self, node: &Arc<WaitRegistration>) {
        if node.queued() {
            node.unlink();
            self.queued = false;
        }
    }
}

impl TaskNotification {
    /// Creates a new unnotified [`TaskNotification`] with value `0`.
    pub const fn new() -> Self {
        Self {
            state: RawSpinLock::new(NotificationState::new()),
            waiter: WaitSet::new(WaitOrder::Fifo),
        }
    }

    /// Reads the stored 32-bit value without modifying pending state.
    pub fn peek_value(&self) -> u32 {
        self.state.lock_irqsave().value
    }

    /// Returns whether a notification is currently pending.
    pub fn is_pending(&self) -> bool {
        self.state.lock_irqsave().pending
    }

    /// Clears the pending flag without changing the stored value and returns
    /// whether a notification had been pending.
    pub fn clear_pending(&self) -> bool {
        let mut state = self.state.lock_irqsave();
        let was_pending = state.pending;
        state.pending = false;
        was_pending
    }

    /// Applies `action`, marks the notification pending, and wakes any blocked receiver.
    ///
    /// Safe in both task context and hard-IRQ context. Returns `Ok(true)` if a
    /// waiting receiver was woken, or `Ok(false)` if the notification was only latched.
    pub fn notify(&self, action: NotifyAction) -> Result<bool, NotificationError> {
        let selected = {
            let mut state = self.state.lock_irqsave();
            state.apply_action(action)?;
            if state.queued {
                state.queued = false;
                self.waiter.pop(None)
            } else {
                None
            }
        };
        if let Some(node) = selected {
            deliver(node);
            return Ok(true);
        }
        Ok(false)
    }

    /// Nonblocking check matching FreeRTOS `xTaskNotifyWait`.
    ///
    /// When pending (even with value `0`), captures the value, clears
    /// `bits_to_clear_on_exit`, clears pending, and returns `Ok(Some(value))`.
    /// When not pending, clears `bits_to_clear_on_entry` and returns `Ok(None)`.
    pub fn try_wait(
        &self,
        bits_to_clear_on_entry: u32,
        bits_to_clear_on_exit: u32,
    ) -> Result<Option<u32>, NotificationError> {
        let mode = ConsumeMode::Wait {
            bits_to_clear_on_entry,
            bits_to_clear_on_exit,
        };
        let mut state = self.state.lock_irqsave();
        if let Some(observed) = state.try_consume(mode) {
            return Ok(Some(observed));
        }
        state.apply_entry_clear(mode);
        Ok(None)
    }

    /// Blocks until a notification is pending and returns its value before exit-clearing.
    pub fn wait(
        &self,
        bits_to_clear_on_entry: u32,
        bits_to_clear_on_exit: u32,
    ) -> Result<u32, NotificationError> {
        self.wait_mode(
            ConsumeMode::Wait {
                bits_to_clear_on_entry,
                bits_to_clear_on_exit,
            },
            None,
            || false,
        )
    }

    /// Blocks until a notification is pending or `deadline` expires.
    pub fn wait_until(
        &self,
        bits_to_clear_on_entry: u32,
        bits_to_clear_on_exit: u32,
        deadline: MonotonicDeadline,
    ) -> Result<u32, NotificationError> {
        self.wait_mode(
            ConsumeMode::Wait {
                bits_to_clear_on_entry,
                bits_to_clear_on_exit,
            },
            Some(deadline),
            || false,
        )
    }

    /// Blocks until a notification is pending or `interrupted` returns true.
    pub fn wait_interruptible(
        &self,
        bits_to_clear_on_entry: u32,
        bits_to_clear_on_exit: u32,
        interrupted: impl FnMut() -> bool,
    ) -> Result<u32, NotificationError> {
        self.wait_mode(
            ConsumeMode::Wait {
                bits_to_clear_on_entry,
                bits_to_clear_on_exit,
            },
            None,
            interrupted,
        )
    }

    /// Nonblocking binary/counting take matching FreeRTOS `ulTaskNotifyTake`.
    ///
    /// Returns `Ok(Some(previous_count))` when the value is non-zero, resetting
    /// the count to `0` when `clear_count_on_exit` is `true` or decrementing by
    /// `1` when `false`.
    pub fn try_take(&self, clear_count_on_exit: bool) -> Result<Option<u32>, NotificationError> {
        let mode = ConsumeMode::Take {
            clear_count_on_exit,
        };
        Ok(self.state.lock_irqsave().try_consume(mode))
    }

    /// Blocks until the notification count is non-zero and consumes it.
    pub fn take(&self, clear_count_on_exit: bool) -> Result<u32, NotificationError> {
        self.wait_mode(
            ConsumeMode::Take {
                clear_count_on_exit,
            },
            None,
            || false,
        )
    }

    /// Blocks until the notification count is non-zero or `deadline` expires.
    pub fn take_until(
        &self,
        clear_count_on_exit: bool,
        deadline: MonotonicDeadline,
    ) -> Result<u32, NotificationError> {
        self.wait_mode(
            ConsumeMode::Take {
                clear_count_on_exit,
            },
            Some(deadline),
            || false,
        )
    }

    /// Blocks until the notification count is non-zero or `interrupted` returns true.
    pub fn take_interruptible(
        &self,
        clear_count_on_exit: bool,
        interrupted: impl FnMut() -> bool,
    ) -> Result<u32, NotificationError> {
        self.wait_mode(
            ConsumeMode::Take {
                clear_count_on_exit,
            },
            None,
            interrupted,
        )
    }

    fn wait_mode(
        &self,
        mode: ConsumeMode,
        deadline: Option<MonotonicDeadline>,
        mut interrupted: impl FnMut() -> bool,
    ) -> Result<u32, NotificationError> {
        current::validate_blocking_context()?;

        {
            let mut state = self.state.lock_irqsave();
            if state.waiter_busy {
                return Err(NotificationError::WaiterBusy);
            }
            if let Some(observed) = state.try_consume(mode) {
                return Ok(observed);
            }
            state.apply_entry_clear(mode);
            state.waiter_busy = true;
        }

        let wake = current::current_thread_handle()?.into_wake_handle();
        let mut guard = ReceiverGuard {
            notification: self,
            node: None,
        };

        loop {
            let mut park = loop {
                if let Some(observed) = self.state.lock_irqsave().try_consume(mode) {
                    return Ok(observed);
                }
                if let Some(error) = cancellation(deadline, interrupted()) {
                    return Err(error);
                }
                if let CurrentParkStart::Prepared(park) = current::begin_current_park()? {
                    break park;
                }
            };

            let queued = if let Some(existing) = guard.node.as_ref().filter(|node| node.queued()) {
                let mut state = self.state.lock_irqsave();
                if let Some(observed) = state.try_consume(mode) {
                    state.cancel_queued(existing);
                    drop(state);
                    park.cancel()?;
                    return Ok(observed);
                }
                if existing.queued() {
                    existing.rearm(park.generation());
                    true
                } else {
                    false
                }
            } else {
                false
            };

            if !queued {
                let mut node = self.waiter.prepare(wake.clone());
                node.start(&park);
                let mut immediate = None;
                let published = node.publish(&self.state, |state| {
                    if let Some(observed) = state.try_consume(mode) {
                        immediate = Some(observed);
                        return false;
                    }
                    state.queued = true;
                    true
                });
                match published {
                    Ok(true) => guard.node = Some(node),
                    Ok(false) => {
                        park.cancel()?;
                        return Ok(
                            immediate.expect("rejected publish must have consumed notification")
                        );
                    }
                    Err(error) => {
                        let error = park.cancel().err().unwrap_or(error);
                        return Err(error.into());
                    }
                }
            }

            if let Some(end) = deadline
                && let Err(error) = park.arm_deadline(end)
            {
                let error = park.cancel().err().unwrap_or(error);
                let mut state = self.state.lock_irqsave();
                if let Some(observed) = state.try_consume(mode) {
                    if let Some(node) = guard.node.as_ref() {
                        state.cancel_queued(node);
                    }
                    return Ok(observed);
                }
                if let Some(node) = guard.node.as_ref() {
                    state.cancel_queued(node);
                }
                return Err(error.into());
            }

            let result = park.commit();
            let failure = match result {
                Err(error) => Some(error.into()),
                Ok(_) => cancellation(deadline, interrupted()),
            };

            let mut state = self.state.lock_irqsave();
            if let Some(observed) = state.try_consume(mode) {
                if let Some(node) = guard.node.as_ref() {
                    state.cancel_queued(node);
                }
                return Ok(observed);
            }
            if let Some(error) = failure {
                if let Some(node) = guard.node.as_ref() {
                    state.cancel_queued(node);
                }
                return Err(error);
            }
        }
    }
}

impl Default for TaskNotification {
    fn default() -> Self {
        Self::new()
    }
}

struct ReceiverGuard<'a> {
    notification: &'a TaskNotification,
    node: Option<Arc<WaitRegistration>>,
}

impl Drop for ReceiverGuard<'_> {
    fn drop(&mut self) {
        {
            let mut state = self.notification.state.lock_irqsave();
            if let Some(node) = self.node.as_ref() {
                state.cancel_queued(node);
            }
            state.waiter_busy = false;
        }
        if let Some(node) = self.node.take() {
            node.unbind();
        }
    }
}

fn cancellation(
    deadline: Option<MonotonicDeadline>,
    interrupted: bool,
) -> Option<NotificationError> {
    if interrupted {
        Some(NotificationError::Interrupted)
    } else if deadline.is_some_and(|end| task_runtime::monotonic_now().reached(end)) {
        Some(NotificationError::TimedOut)
    } else {
        None
    }
}

fn deliver(node: Arc<WaitRegistration>) {
    let system =
        runtime_task_system().expect("registered notification waiter has a live scheduler");
    system.wake_park_generation(&node.wake.core, node.generation());
    if task_runtime::in_hard_irq() {
        system.retired_waiters.push(node);
        system.publish_resource_release_ready();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_zero_value_is_distinct_from_unnotified() {
        let mut state = NotificationState::new();
        let wait_all = ConsumeMode::Wait {
            bits_to_clear_on_entry: 0,
            bits_to_clear_on_exit: 0,
        };
        assert_eq!(state.try_consume(wait_all), None);

        state
            .apply_action(NotifyAction::SetValueWithOverwrite(0))
            .unwrap();
        assert!(state.pending);
        assert_eq!(state.value, 0);
        assert_eq!(state.try_consume(wait_all), Some(0));
        assert!(!state.pending);
        assert_eq!(state.try_consume(wait_all), None);
    }

    #[test]
    fn actions_entry_exit_clears_and_counting_take_share_one_state() {
        let mut state = NotificationState::new();

        // SetBits and SetValueWithoutOverwrite rejection while pending.
        state.apply_action(NotifyAction::SetBits(0b0101)).unwrap();
        assert_eq!(
            state.apply_action(NotifyAction::SetValueWithoutOverwrite(0xAA)),
            Err(NotificationError::AlreadyPending)
        );
        assert_eq!(state.value, 0b0101);

        // Entry clear does NOT run while already pending; exit clear masks returned value afterwards.
        let wait_mode = ConsumeMode::Wait {
            bits_to_clear_on_entry: 0b0100,
            bits_to_clear_on_exit: 0b0001,
        };
        assert_eq!(state.try_consume(wait_mode), Some(0b0101));
        assert_eq!(state.value, 0b0100);
        assert!(!state.pending);

        // Entry clear runs when unnotified.
        state.apply_entry_clear(wait_mode);
        assert_eq!(state.value, 0);

        // SetValueWithoutOverwrite succeeds once pending cleared.
        state
            .apply_action(NotifyAction::SetValueWithoutOverwrite(2))
            .unwrap();
        state.apply_action(NotifyAction::Increment).unwrap();
        assert_eq!(state.value, 3);

        let counting = ConsumeMode::Take {
            clear_count_on_exit: false,
        };
        let binary = ConsumeMode::Take {
            clear_count_on_exit: true,
        };
        assert_eq!(state.try_consume(counting), Some(3));
        assert!(state.pending);
        assert_eq!(state.try_consume(binary), Some(2));
        assert_eq!(state.value, 0);
        assert!(!state.pending);
        assert_eq!(state.try_consume(counting), None);

        // NoAction sets pending without changing value; counting take ignores 0.
        state.apply_action(NotifyAction::NoAction).unwrap();
        assert!(state.pending);
        assert_eq!(state.try_consume(counting), None);
        assert_eq!(state.try_consume(wait_mode), Some(0));
    }
}
