//! Single-receiver 32-bit task notifications with borrowed IRQ wake delivery.

use alloc::sync::Arc;

use crate::{
    runtime::{context::runtime_task_system, task_runtime},
    sync::RawSpinLock,
    thread::{
        TaskError, ThreadHandle, ThreadId, ThreadWakeHandle, WaitWakeClaim, WaitWakeDelivery,
        WakeIntent,
        current::{
            CurrentParkStart, acquire_blocking_permit, current_thread_id,
            park::begin_current_park_with_permit,
        },
    },
    time::MonotonicDeadline,
};

/// A change to the value; any successful change independently marks it pending.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NotifyAction {
    /// Leave the stored value unchanged.
    NoAction,
    /// Set the indicated bits.
    SetBits(u32),
    /// Increment the count, wrapping at `u32::MAX`.
    Increment,
    /// Replace the value even when pending.
    Overwrite(u32),
    /// Replace the value only when no notification is pending.
    SetIfNotPending(u32),
}

/// Blocking policy for a notification receive.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NotifyWait {
    /// Sample the slot without registering a waiter or applying the entry mask.
    Poll,
    /// Wait without a scheduler deadline.
    Forever,
    /// Use this absolute monotonic deadline across all park attempts.
    Until(MonotonicDeadline),
}

/// The scheduling effect associated with an accepted notification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NotifyWake {
    /// Did not cause a strictly higher fixed-priority local wakeup.
    NoLocalPreemption,
    /// Made a higher fixed-priority receiver runnable on the producing CPU.
    HigherLocalPriority,
    /// The value was published, but the scheduler could not deliver the wake.
    /// Another `NoAction` post can retry the wake without repeating the update.
    Unavailable,
}

/// Whether the value and pending state were updated by a notification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NotifyStatus {
    /// The notification was published with this scheduling result.
    Accepted(NotifyWake),
    /// A pending notification prevented a non-overwriting update.
    WouldOverwrite,
}

/// Snapshot and outcome of one notification transaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NotifyOutcome {
    /// Value before this attempt, even if the update was refused.
    pub previous_value: u32,
    /// The update and scheduling outcome.
    pub status: NotifyStatus,
}

/// The last sample taken by the receiver, before applying an exit mask.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NotifySample {
    /// Slot value, including on a timed-out wait.
    pub value: u32,
    /// Whether a notification was still pending at the sample.
    pub pending: bool,
}

/// Failure to use a notification slot or to complete a receive transaction.
#[derive(Debug, Eq, PartialEq, thiserror::Error)]
pub enum TaskNotificationError {
    /// The slot was already bound to a receiver.
    #[error("task notification already has a receiver")]
    AlreadyBound,
    /// The slot has no receiver, or this caller does not own the receive end.
    #[error("task notification is not bound to this receiver")]
    NotReceiver,
    /// The receiver has closed the slot.
    #[error("task notification is closed")]
    Closed,
    /// The runtime rejected a park or another task-context operation.
    #[error(transparent)]
    Task(#[from] TaskError),
}

/// The value slot for one task, bound before the receiver can run.
///
/// The slot holds only a receiver identity and a park generation. In
/// particular, a slot attached to a task does not keep the task alive.
#[derive(Debug)]
pub struct TaskNotification {
    slot: RawSpinLock<Slot>,
}

/// A producer owning a stable wake capability for one [`TaskNotification`].
///
/// Retain this capability independently of the receiver (not in an extension
/// owned by that thread). Hard-IRQ callers borrow it synchronously; acquire and
/// release owning references in task context and drain IRQ borrowers before drop.
#[derive(Debug)]
pub struct TaskNotificationSender {
    notification: Arc<TaskNotification>,
    wake: ThreadWakeHandle,
}

impl TaskNotification {
    /// Creates an unbound zero-valued slot with no pending notification.
    pub const fn new() -> Self {
        Self {
            slot: RawSpinLock::new(Slot {
                receiver: Receiver::Unbound,
                value: 0,
                pending: false,
                waiter: None,
            }),
        }
    }

    /// Binds the receive end once and returns its task/IRQ producer capability.
    ///
    /// Call from task context before publishing the slot to `receiver`.
    pub fn bind(
        self: &Arc<Self>,
        receiver: &ThreadHandle,
    ) -> Result<TaskNotificationSender, TaskNotificationError> {
        if task_runtime::in_hard_irq() {
            return Err(TaskError::UnsafeContext.into());
        }
        {
            let mut slot = self.slot.lock_irqsave();
            match slot.receiver {
                Receiver::Unbound => slot.receiver = Receiver::Bound(receiver.id()),
                Receiver::Bound(_) => return Err(TaskNotificationError::AlreadyBound),
                Receiver::Closed => return Err(TaskNotificationError::Closed),
            }
        }
        Ok(TaskNotificationSender {
            notification: Arc::clone(self),
            wake: receiver.wake_handle(),
        })
    }

    /// Samples and consumes a pending notification, which may have value zero.
    ///
    /// Only the bound task may receive. Entry bits are cleared on the first
    /// park registration, and exit bits only when the final sample is pending.
    pub fn wait(
        &self,
        clear_on_entry: u32,
        clear_on_exit: u32,
        wait: NotifyWait,
    ) -> Result<NotifySample, TaskNotificationError> {
        self.receive(
            Receive::Bits {
                clear_on_entry,
                clear_on_exit,
            },
            wait,
        )
    }

    /// Waits for a count, then clears it or decrements it by one.
    ///
    /// Returns the previous count and clears pending even if a nonzero count
    /// remains. A notification after registering a wait can return count zero.
    pub fn take(&self, clear_count: bool, wait: NotifyWait) -> Result<u32, TaskNotificationError> {
        self.receive(Receive::Count { clear_count }, wait)
            .map(|sample| sample.value)
    }

    /// Clears and returns the pending bit without changing the value or waiter.
    pub fn clear_state(&self) -> Result<bool, TaskNotificationError> {
        let mut slot = self.slot.lock_irqsave();
        slot.ensure_open()?;
        Ok(core::mem::take(&mut slot.pending))
    }

    /// Clears selected value bits and returns the value before the operation.
    pub fn clear_value(&self, mask: u32) -> Result<u32, TaskNotificationError> {
        let mut slot = self.slot.lock_irqsave();
        slot.ensure_open()?;
        let previous = slot.value;
        slot.value &= !mask;
        Ok(previous)
    }

    /// Closes the slot before the receiver exits. Later producers are rejected.
    pub fn close(&self) -> Result<(), TaskNotificationError> {
        let _permit = acquire_blocking_permit()?;
        let receiver = current_thread_id()?;
        let mut slot = self.slot.lock_irqsave();
        slot.ensure_receiver(receiver)?;
        slot.receiver = Receiver::Closed;
        slot.waiter = None;
        Ok(())
    }

    fn receive(
        &self,
        operation: Receive,
        wait: NotifyWait,
    ) -> Result<NotifySample, TaskNotificationError> {
        let permit = acquire_blocking_permit()?;
        let receiver = current_thread_id()?;
        let mut resumed = false;
        let mut registered = false;
        loop {
            let mut slot = self.slot.lock_irqsave();
            slot.ensure_receiver(receiver)?;
            // A sender can release this attempt even if another task clears
            // pending before the receiver obtains the final sample.
            let notified = resumed && slot.waiter.take().is_some_and(Waiter::notified);
            if notified || operation.ready(&slot) || wait.expired() {
                return Ok(operation.consume(&mut slot));
            }

            // The slot lock excludes IRQ publication between the condition
            // check and generation registration. No sender takes scheduler
            // locks while holding the slot lock.
            let CurrentParkStart::Prepared(mut park) = begin_current_park_with_permit(&permit)?
            else {
                continue;
            };
            let generation = park.generation();
            if !registered {
                operation.prepare(&mut slot);
                registered = true;
            }
            slot.waiter = Some(Waiter::Registered(generation));
            drop(slot);

            if let NotifyWait::Until(deadline) = wait
                && let Err(error) = park.arm_deadline(deadline)
            {
                self.revoke(generation);
                park.cancel()?;
                return Err(error.into());
            }
            if let Err(error) = park.commit() {
                self.revoke(generation);
                return Err(error.into());
            }
            resumed = true;
        }
    }

    fn revoke(&self, generation: u64) {
        let mut slot = self.slot.lock_irqsave();
        if slot
            .waiter
            .is_some_and(|waiter| waiter.generation() == generation)
        {
            slot.waiter = None;
        }
    }
}

impl Default for TaskNotification {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskNotificationSender {
    /// Publishes a value update in task or hard IRQ context and wakes at most
    /// one specific park attempt. The call does not allocate or release any
    /// owning references, and does not retain a borrow into the receiver stack.
    pub fn notify(&self, action: NotifyAction) -> Result<NotifyOutcome, TaskNotificationError> {
        let (previous_value, generation) = {
            let mut slot = self.notification.slot.lock_irqsave();
            slot.ensure_open()?;
            let previous_value = slot.value;
            if !slot.publish(action) {
                return Ok(NotifyOutcome {
                    previous_value,
                    status: NotifyStatus::WouldOverwrite,
                });
            }
            let generation = match slot.waiter {
                Some(Waiter::Registered(generation) | Waiter::Retry(generation)) => {
                    slot.waiter = Some(Waiter::Notified(generation));
                    Some(generation)
                }
                Some(Waiter::Notified(_)) | None => None,
            };
            (previous_value, generation)
        };

        let wake = match generation.map(|generation| self.wake_generation(generation)) {
            Some(WaitWakeDelivery::Delivered {
                higher_local_priority: true,
            }) => NotifyWake::HigherLocalPriority,
            Some(WaitWakeDelivery::Unavailable) => {
                let mut slot = self.notification.slot.lock_irqsave();
                if let Some(generation) = generation
                    && slot.waiter == Some(Waiter::Notified(generation))
                {
                    slot.waiter = Some(Waiter::Retry(generation));
                }
                NotifyWake::Unavailable
            }
            _ => NotifyWake::NoLocalPreemption,
        };
        Ok(NotifyOutcome {
            previous_value,
            status: NotifyStatus::Accepted(wake),
        })
    }

    fn wake_generation(&self, generation: u64) -> WaitWakeDelivery {
        let Ok(system) = runtime_task_system() else {
            return WaitWakeDelivery::Unavailable;
        };
        // The slot selected this generation once; the scheduler only observes
        // this stack-local claim during this call and rejects stale generations.
        let claim = WaitWakeClaim::new(self.wake.thread_id(), generation);
        let selected = claim.select();
        debug_assert!(selected);
        system.wake_wait_claim_from_current_cpu(&self.wake.core, &claim, WakeIntent::Normal)
    }
}

#[derive(Debug, Eq, PartialEq)]
enum Receiver {
    Unbound,
    Bound(ThreadId),
    Closed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Waiter {
    Registered(u64),
    Notified(u64),
    Retry(u64),
}

impl Waiter {
    fn generation(self) -> u64 {
        match self {
            Self::Registered(generation) | Self::Notified(generation) | Self::Retry(generation) => {
                generation
            }
        }
    }

    fn notified(self) -> bool {
        matches!(self, Self::Notified(_) | Self::Retry(_))
    }
}

#[derive(Debug)]
struct Slot {
    receiver: Receiver,
    value: u32,
    pending: bool,
    waiter: Option<Waiter>,
}

impl Slot {
    fn ensure_receiver(&self, receiver: ThreadId) -> Result<(), TaskNotificationError> {
        match self.receiver {
            Receiver::Bound(owner) if owner == receiver => Ok(()),
            Receiver::Closed => Err(TaskNotificationError::Closed),
            _ => Err(TaskNotificationError::NotReceiver),
        }
    }

    fn ensure_open(&self) -> Result<(), TaskNotificationError> {
        match self.receiver {
            Receiver::Bound(_) => Ok(()),
            Receiver::Unbound => Err(TaskNotificationError::NotReceiver),
            Receiver::Closed => Err(TaskNotificationError::Closed),
        }
    }

    fn publish(&mut self, action: NotifyAction) -> bool {
        match action {
            NotifyAction::NoAction => (),
            NotifyAction::SetBits(bits) => self.value |= bits,
            NotifyAction::Increment => self.value = self.value.wrapping_add(1),
            NotifyAction::SetIfNotPending(_) if self.pending => return false,
            NotifyAction::SetIfNotPending(value) | NotifyAction::Overwrite(value) => {
                self.value = value
            }
        }
        self.pending = true;
        true
    }
}

impl NotifyWait {
    fn expired(self) -> bool {
        match self {
            Self::Poll => true,
            Self::Forever => false,
            Self::Until(deadline) => task_runtime::monotonic_now().reached(deadline),
        }
    }
}

#[derive(Clone, Copy)]
enum Receive {
    Bits {
        clear_on_entry: u32,
        clear_on_exit: u32,
    },
    Count {
        clear_count: bool,
    },
}

impl Receive {
    fn ready(self, slot: &Slot) -> bool {
        match self {
            Self::Bits { .. } => slot.pending,
            Self::Count { .. } => slot.value != 0,
        }
    }

    fn prepare(self, slot: &mut Slot) {
        match self {
            Self::Bits { clear_on_entry, .. } => slot.value &= !clear_on_entry,
            // Taking a zero count can replace an earlier zero-valued pending
            // notification with the new wait registration.
            Self::Count { .. } => slot.pending = false,
        }
    }

    fn consume(self, slot: &mut Slot) -> NotifySample {
        let sample = NotifySample {
            value: slot.value,
            pending: core::mem::take(&mut slot.pending),
        };
        match self {
            Self::Bits { clear_on_exit, .. } if sample.pending => slot.value &= !clear_on_exit,
            Self::Count { clear_count: true } => slot.value = 0,
            Self::Count { clear_count: false } if slot.value != 0 => slot.value -= 1,
            _ => (),
        }
        sample
    }
}
