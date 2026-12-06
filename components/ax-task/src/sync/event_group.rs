//! Task-context event bits with broadcast snapshot and optional clear-on-exit.

use alloc::{sync::Arc, vec::Vec};
use core::{
    num::NonZeroU32,
    sync::atomic::{AtomicU32, Ordering},
};

use super::{Mutex, WaitQueue};
use crate::{
    runtime::task_runtime,
    thread::{TaskError, current},
    time::MonotonicDeadline,
};

/// Which requested bits must be set before the wait succeeds.
#[derive(Clone, Copy)]
pub enum EventMatch {
    /// At least one bit.
    Any,
    /// Every requested bit.
    All,
}

impl EventMatch {
    fn matches(self, bits: u32, mask: NonZeroU32) -> bool {
        let matched = bits & mask.get();
        match self {
            Self::Any => matched != 0,
            Self::All => matched == mask.get(),
        }
    }
}

/// Failure to wait for an event group.
#[derive(Debug, thiserror::Error)]
pub enum EventGroupError {
    /// The deadline expired before the event was granted.
    #[error("event group wait timed out")]
    TimedOut,
    /// The scheduler rejected the call.
    #[error(transparent)]
    Task(#[from] TaskError),
}

struct Waiter {
    mode: EventMatch,
    mask: NonZeroU32,
    clear: bool,
    deadline: Option<MonotonicDeadline>,
    snapshot: AtomicU32,
    ready: WaitQueue,
}

struct State {
    bits: u32,
    waiters: Vec<Arc<Waiter>>,
}

/// Shared level-triggered event bits. All operations run in task context.
pub struct EventGroup {
    state: Mutex<State>,
}

impl EventGroup {
    /// Starts with the specified bits set.
    pub const fn new(bits: u32) -> Self {
        Self {
            state: Mutex::new(State {
                bits,
                waiters: Vec::new(),
            }),
        }
    }

    /// Sets bits and grants every matching waiter the same pre-clear snapshot.
    pub fn set_bits(&self, bits: u32) {
        let ready = {
            let mut state = self.state.lock();
            let now = task_runtime::monotonic_now();
            let snapshot = state.bits | bits;
            let mut clear = 0;
            let ready: Vec<_> = state
                .waiters
                .extract_if(.., |waiter| {
                    if waiter
                        .deadline
                        .is_some_and(|deadline| now.reached(deadline))
                        || !waiter.mode.matches(snapshot, waiter.mask)
                    {
                        return false;
                    }
                    if waiter.clear {
                        clear |= waiter.mask.get();
                    }
                    waiter.snapshot.store(snapshot, Ordering::Release);
                    true
                })
                .collect();
            state.bits = snapshot & !clear;
            ready
        };
        for waiter in ready {
            waiter.ready.notify_one();
        }
    }

    /// Clears the specified bits and returns the previous snapshot.
    pub fn clear_bits(&self, bits: u32) -> u32 {
        let mut state = self.state.lock();
        let previous = state.bits;
        state.bits &= !bits;
        previous
    }

    /// Waits for any/all requested bits. On success returns the full snapshot.
    /// A set that grants the event before the deadline wins even if its
    /// notification reaches the waiter after the deadline.
    pub fn wait_bits(
        &self,
        mask: NonZeroU32,
        mode: EventMatch,
        clear: bool,
        deadline: Option<MonotonicDeadline>,
    ) -> Result<u32, EventGroupError> {
        current::validate_blocking_context()?;
        let waiter = {
            let mut state = self.state.lock();
            if mode.matches(state.bits, mask) {
                let snapshot = state.bits;
                if clear {
                    state.bits &= !mask.get();
                }
                return Ok(snapshot);
            }
            let waiter = Arc::new(Waiter {
                mode,
                mask,
                clear,
                deadline,
                snapshot: AtomicU32::new(0),
                ready: WaitQueue::new(),
            });
            state.waiters.push(Arc::clone(&waiter));
            waiter
        };
        let granted = || waiter.snapshot.load(Ordering::Acquire) != 0;
        let result = match deadline {
            Some(limit) => waiter
                .ready
                .try_wait_until_deadline(limit, granted)
                .map(|_| ()),
            None => waiter.ready.try_wait_until(granted),
        };
        let mut state = self.state.lock();
        // This lock arbitrates cleanup against a grant recorded before expiry,
        // regardless of whether the park has already reported a timeout.
        let snapshot = waiter.snapshot.load(Ordering::Acquire);
        if snapshot != 0 {
            return Ok(snapshot);
        }
        state.waiters.retain(|entry| !Arc::ptr_eq(entry, &waiter));
        result?;
        Err(EventGroupError::TimedOut)
    }
}
