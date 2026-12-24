//! Single-use replies from runtime workers to task-context submitters.

use alloc::sync::Arc;

use crate::task::sync::{RawSpinLock, WaitQueue};

struct Reply<T> {
    // Both endpoints run in task context. Only move the value under the
    // spin lock, never sleep, notify or run a destructor while holding it.
    result: RawSpinLock<Option<T>>,
    wait: WaitQueue,
}

/// Owned by one queued request. Every accepted request must complete, even
/// when the worker is stopping.
pub(crate) struct Completion<T>(Arc<Reply<T>>);

pub(crate) struct Waiter<T>(Arc<Reply<T>>);

pub(crate) fn pair<T>() -> (Completion<T>, Waiter<T>) {
    let reply = Arc::new(Reply {
        result: RawSpinLock::new(None),
        wait: WaitQueue::new(),
    });
    (Completion(reply.clone()), Waiter(reply))
}

impl<T> Completion<T> {
    pub(crate) fn complete(self, result: T) {
        *self.0.result.lock() = Some(result);
        self.0.wait.notify_one();
    }
}

impl<T> Waiter<T> {
    pub(crate) fn wait(self) -> T {
        if let Some(result) = self.0.result.lock().take() {
            return result;
        }
        // The queue rechecks the predicate across registration. Only this
        // waiter can take the value, so it stays ready until consumed.
        self.0.wait.wait_until(|| self.0.result.lock().is_some());
        self.0
            .result
            .lock()
            .take()
            .expect("worker reply disappeared")
    }
}
