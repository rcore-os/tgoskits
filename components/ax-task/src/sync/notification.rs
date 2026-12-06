//! Coalescing notification for a single receiving task.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};

use super::WaitQueue;
use crate::{
    runtime::task_runtime,
    thread::{TaskError, ThreadId, current},
};

struct Notification {
    pending: AtomicBool,
    wait: WaitQueue,
}

/// A shareable sender for a single receiving task.
#[derive(Clone)]
pub struct NotificationSender(Arc<Notification>);

impl NotificationSender {
    /// Posts a notification from task context. Multiple pending posts coalesce.
    ///
    /// # Panics
    ///
    /// Panics if called from hard IRQ context.
    pub fn notify(&self) {
        assert!(
            !task_runtime::in_hard_irq(),
            "notification requires task context"
        );
        self.0.pending.store(true, Ordering::Release);
        self.0.wait.notify_one();
    }
}

/// A notification receiver bound to a single task.
pub struct TaskNotification {
    owner: ThreadId,
    notification: Arc<Notification>,
}

impl TaskNotification {
    /// Binds a receiver to the current task and creates a shareable sender.
    pub fn for_current() -> Result<(Self, NotificationSender), TaskError> {
        current::validate_blocking_context()?;
        let owner = current::current_thread_id()?;
        let notification = Arc::new(Notification {
            pending: AtomicBool::new(false),
            wait: WaitQueue::new(),
        });
        let sender = NotificationSender(Arc::clone(&notification));
        Ok((
            Self {
                owner,
                notification,
            },
            sender,
        ))
    }

    /// Consumes one pending notification or waits for one.
    pub fn wait(&mut self) -> Result<(), TaskError> {
        current::validate_blocking_context()?;
        if current::current_thread_id()? != self.owner {
            return Err(TaskError::InvalidConfiguration);
        }
        let notification = &self.notification;
        notification
            .wait
            .try_wait_until(|| notification.pending.load(Ordering::Acquire))?;
        notification.pending.swap(false, Ordering::AcqRel);
        Ok(())
    }
}
