//! Task-context wait and notification helpers for the block runtime.

use alloc::{sync::Arc, vec::Vec};
use core::time::Duration;

use crate::{
    BlockError, BlockResult,
    os::{BlockNotification, runtime_ops, sync::RawSpinLock},
};

/// Task-context waiters whose wakeups must not be coalesced with each other.
///
/// Each blocked task owns an independent notification. State owners publish
/// their state transition first and then wake the registered tasks. Registering
/// before rechecking the predicate closes the transition-to-sleep race.
pub struct TaskWaiters {
    notifications: RawSpinLock<Vec<Arc<dyn BlockNotification>>>,
    #[cfg(any(test, feature = "host-test"))]
    registration_hook: RawSpinLock<Option<alloc::boxed::Box<dyn FnOnce() + Send>>>,
    #[cfg(any(test, feature = "host-test"))]
    waiting_hook: RawSpinLock<Option<alloc::boxed::Box<dyn FnOnce() + Send>>>,
}

impl TaskWaiters {
    /// Creates an empty waiter set.
    pub const fn new() -> Self {
        Self {
            notifications: RawSpinLock::new(Vec::new()),
            #[cfg(any(test, feature = "host-test"))]
            registration_hook: RawSpinLock::new(None),
            #[cfg(any(test, feature = "host-test"))]
            waiting_hook: RawSpinLock::new(None),
        }
    }

    /// Creates an empty waiter set with every lock backend initialized.
    ///
    /// Use this constructor for runtime-created waiter sets that may be
    /// published to another task or CPU. The const constructor remains
    /// available for native const-ready backends.
    pub fn new_initialized() -> Self {
        Self {
            notifications: RawSpinLock::new_initialized(Vec::new()),
            #[cfg(any(test, feature = "host-test"))]
            registration_hook: RawSpinLock::new_initialized(None),
            #[cfg(any(test, feature = "host-test"))]
            waiting_hook: RawSpinLock::new_initialized(None),
        }
    }

    /// Registers the current task and sleeps when `should_wait` remains true.
    ///
    /// This function is task-context only. `should_wait` must only observe the
    /// state whose publisher calls [`notify_all`](Self::notify_all).
    pub fn wait_while(&self, should_wait: impl FnOnce() -> bool) -> BlockResult {
        self.wait_while_until(None, should_wait)
    }

    /// Like `wait_while`, with an optional absolute monotonic deadline.
    pub(crate) fn wait_while_until(
        &self,
        deadline: Option<Duration>,
        should_wait: impl FnOnce() -> bool,
    ) -> BlockResult {
        let runtime = runtime_ops()?;
        if !runtime.can_block() {
            return Err(BlockError::WouldBlock);
        }
        let notification = runtime.notification();
        self.register_with(&notification, |spare, required| {
            spare
                .try_reserve_exact(required)
                .map_err(|_| BlockError::NoMemory)
        })?;

        #[cfg(any(test, feature = "host-test"))]
        {
            let hook = self.registration_hook.lock_irqsave().take();
            if let Some(hook) = hook {
                hook();
            }
        }
        if should_wait() {
            #[cfg(any(test, feature = "host-test"))]
            {
                let hook = self.waiting_hook.lock_irqsave().take();
                if let Some(hook) = hook {
                    hook();
                }
            }
            if let Some(deadline) = deadline {
                let remaining = deadline.saturating_sub(crate::os::monotonic_time());
                if remaining.is_zero() || notification.wait_timeout(remaining) {
                    self.remove(&notification);
                    return Err(BlockError::TimedOut);
                }
            } else {
                notification.wait();
            }
        }
        self.remove(&notification);
        Ok(())
    }

    fn register_with(
        &self,
        notification: &Arc<dyn BlockNotification>,
        mut reserve: impl FnMut(&mut Vec<Arc<dyn BlockNotification>>, usize) -> BlockResult,
    ) -> BlockResult {
        let mut spare = Vec::new();
        loop {
            let mut notifications = self.notifications.lock_irqsave();
            if notifications.len() == notifications.capacity() {
                let required = notifications
                    .len()
                    .checked_add(1)
                    .ok_or(BlockError::NoMemory)?;
                if spare.capacity() < required {
                    drop(notifications);
                    reserve(&mut spare, required)?;
                    continue;
                }
                // Allocation and old-buffer release happen outside IRQ
                // exclusion. A concurrent registrar may require another try.
                spare.append(&mut notifications);
                core::mem::swap(&mut spare, &mut notifications);
            }
            notifications.push(Arc::clone(notification));
            return Ok(());
        }
    }

    /// Wakes one registered task.
    pub fn notify_one(&self) {
        let notification = {
            let mut notifications = self.notifications.lock_irqsave();
            if notifications.is_empty() {
                None
            } else {
                let notification = notifications.remove(0);
                Some(notification)
            }
        };
        if let Some(notification) = notification {
            notification.notify();
        }
    }

    /// Wakes every task registered before the associated state publication.
    pub fn notify_all(&self) {
        self.wake_all(|notification| notification.notify());
    }

    fn wake_all(&self, notify: impl Fn(&dyn BlockNotification)) {
        let notifications = {
            let mut notifications = self.notifications.lock_irqsave();
            core::mem::take(&mut *notifications)
        };
        for notification in notifications {
            notify(&*notification);
        }
    }

    fn remove(&self, notification: &Arc<dyn BlockNotification>) {
        let mut notifications = self.notifications.lock_irqsave();
        if let Some(index) = notifications
            .iter()
            .position(|candidate| Arc::ptr_eq(candidate, notification))
        {
            notifications.remove(index);
        }
    }

    #[cfg(any(test, feature = "host-test"))]
    /// Installs a one-shot hook that runs after the current task registers.
    ///
    /// The hook runs before the wait predicate is rechecked. This method is
    /// available only for host tests and panics if a hook is already installed.
    pub fn set_registration_hook(&self, hook: impl FnOnce() + Send + 'static) {
        let previous = self
            .registration_hook
            .lock_irqsave()
            .replace(alloc::boxed::Box::new(hook));
        assert!(
            previous.is_none(),
            "waiter registration hook already installed"
        );
    }

    #[cfg(any(test, feature = "host-test"))]
    /// Installs a one-shot hook that runs immediately before sleeping.
    ///
    /// This method is available only for host tests and panics if a hook is
    /// already installed.
    pub fn set_waiting_hook(&self, hook: impl FnOnce() + Send + 'static) {
        let previous = self
            .waiting_hook
            .lock_irqsave()
            .replace(alloc::boxed::Box::new(hook));
        assert!(previous.is_none(), "waiter waiting hook already installed");
    }

    #[cfg(any(test, feature = "host-test"))]
    /// Returns the number of tasks currently registered to wait.
    pub fn len(&self) -> usize {
        self.notifications.lock_irqsave().len()
    }
    #[cfg(any(test, feature = "host-test"))]
    /// Returns whether no task is currently registered to wait.
    pub fn is_empty(&self) -> bool {
        self.notifications.lock_irqsave().is_empty()
    }
}

impl Default for TaskWaiters {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BlockError;

    #[test]
    fn registration_allocation_runs_unlocked_and_failure_adds_no_waiter() {
        crate::os::task::install_test_runtime_ops();
        let waiters = TaskWaiters::new_initialized();
        let notification = runtime_ops().unwrap().notification();
        let result = waiters.register_with(&notification, |_, _| {
            assert!(waiters.notifications.try_lock_irqsave().is_some());
            Err(BlockError::NoMemory)
        });
        assert_eq!(result, Err(BlockError::NoMemory));
        assert_eq!(waiters.len(), 0);
    }

    #[test]
    fn notification_between_registration_and_predicate_is_not_lost() {
        crate::os::task::install_test_runtime_ops();
        let waiters = TaskWaiters::new_initialized();
        waiters
            .wait_while(|| {
                waiters.notify_all();
                true
            })
            .unwrap();
        assert_eq!(waiters.len(), 0);
    }
}
