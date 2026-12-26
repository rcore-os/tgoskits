// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Frame deadlines and delayed display shutdown share one monotonic queue.
//! Arming is allocation-free, including from the vblank interrupt path.

use alloc::{boxed::Box, string::String};
use core::{
    ptr,
    sync::atomic::{AtomicUsize, Ordering},
};

use ax_lazyinit::OnceLock;
#[cfg(any(not(test), axtest))]
use ax_task::sync::PreemptGuard;
#[cfg(any(not(test), axtest))]
use ax_task::sync::{RawSpinLock, WaitQueue};

use crate::compat::drm::runtime::{
    clock,
    config::{EAGAIN, ENOMEM},
    worker,
};
#[cfg(all(test, not(axtest)))]
use crate::compat::drm::test_support::{host_wait_timeout_until, host_wake_all};

type Callback = unsafe fn(*mut Timer) -> bool;

/// Embedded in a CRTC. Zeroed storage is an inactive timer. Queue access
/// serializes all fields, including the timestamp read by the display driver.
#[derive(Default)]
pub(crate) struct Timer {
    next: *mut Timer,
    deadline: u64,
    interval: u64,
    callback: Option<Callback>,
}

struct Queue {
    first: *mut Timer,
    running: *mut Timer,
    restart: bool,
    draining: bool,
}

// SAFETY: Only the queue lock accesses the links. The owner keeps each timer
// at a stable address through synchronous teardown, including during callbacks.
unsafe impl Send for Queue {}

impl Queue {
    const fn new() -> Self {
        Self {
            first: ptr::null_mut(),
            running: ptr::null_mut(),
            restart: false,
            draining: false,
        }
    }

    fn remove(&mut self, timer: *mut Timer) {
        if self.running == timer {
            self.restart = false;
        }
        let mut link = &raw mut self.first;
        // SAFETY: The lock protects every link up to the null terminator.
        unsafe {
            while !(*link).is_null() {
                let current = *link;
                if current == timer {
                    *link = (*current).next;
                    (*current).next = ptr::null_mut();
                    return;
                }
                link = &raw mut (*current).next;
            }
        }
    }

    /// # Safety
    /// The timer is live, initialized and not currently linked.
    unsafe fn insert(&mut self, timer: *mut Timer) {
        let mut link = &raw mut self.first;
        // SAFETY: All reached timers are retained and links are exclusive.
        unsafe {
            while !(*link).is_null() && (**link).deadline <= (*timer).deadline {
                link = &raw mut (**link).next;
            }
            (*timer).next = *link;
            *link = timer;
        }
    }

    fn next(&mut self, now: u64) -> Dispatch {
        let timer = self.first;
        if timer.is_null() {
            return Dispatch::Sleep(None);
        }
        // SAFETY: The owner retains the head until removal and completion.
        unsafe {
            let deadline = (*timer).deadline;
            if deadline > now {
                return Dispatch::Sleep(Some(deadline));
            }
            self.remove(timer);
            self.running = timer;
            let interval = (*timer).interval;
            self.restart = interval != 0;
            if self.restart {
                // Advance from the previous edge, skipping missed frames
                // without adding callback latency to every subsequent frame.
                (*timer).deadline = now.saturating_add(interval - (now - deadline) % interval);
            }
            Dispatch::Run(
                timer,
                (*timer).callback.expect("armed timer requires a callback"),
            )
        }
    }

    fn finish(&mut self, repeat: bool) -> bool {
        let timer = core::mem::take(&mut self.running);
        if core::mem::take(&mut self.restart) && repeat {
            // SAFETY: No concurrent arm or cancellation superseded this
            // callback. The detached timer is retained until we unlock.
            unsafe { self.insert(timer) };
        }
        core::mem::take(&mut self.draining)
    }
}

enum Dispatch {
    Sleep(Option<u64>),
    Run(*mut Timer, Callback),
}

#[cfg(any(not(test), axtest))]
static QUEUE: RawSpinLock<Queue> = RawSpinLock::new(Queue::new());
#[cfg(all(test, not(axtest)))]
static QUEUE: std::sync::Mutex<Queue> = std::sync::Mutex::new(Queue::new());
#[cfg(any(not(test), axtest))]
static TIMER_WAITERS: WaitQueue = WaitQueue::new();
static GENERATION: AtomicUsize = AtomicUsize::new(0);

fn locked<T>(f: impl FnOnce(&mut Queue) -> T) -> T {
    #[cfg(any(not(test), axtest))]
    let mut queue = QUEUE.lock_irqsave();
    #[cfg(all(test, not(axtest)))]
    let mut queue = QUEUE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    f(&mut queue)
}

fn notify_timer_waiters() {
    #[cfg(any(not(test), axtest))]
    TIMER_WAITERS.notify_all();
    #[cfg(all(test, not(axtest)))]
    host_wake_all();
}

fn wait_timer_until(timeout_ns: Option<u64>, ready: impl Fn() -> bool) {
    #[cfg(any(not(test), axtest))]
    if let Some(timeout) = timeout_ns {
        TIMER_WAITERS.wait_timeout_until(core::time::Duration::from_nanos(timeout), ready);
    } else {
        TIMER_WAITERS.wait_until(ready);
    }
    #[cfg(all(test, not(axtest)))]
    host_wait_timeout_until(timeout_ns, &ready);
}

/// # Safety
/// The timer must be embedded in a live display controller. Retain the
/// controller and callback target until drain returns during teardown.
pub(crate) unsafe fn arm(timer: *mut Timer, deadline: u64, interval: u64, callback: Callback) {
    locked(|queue| {
        queue.remove(timer);
        // SAFETY: The lock protects the detached timer. A new arm also
        // overrides any pending restart by a running callback.
        unsafe {
            (*timer).deadline = deadline;
            (*timer).interval = interval;
            (*timer).callback = Some(callback);
            queue.insert(timer);
        }
    });
    GENERATION.fetch_add(1, Ordering::Release);
    notify_timer_waiters();
}

/// The callback may be waiting on a display lock held by the caller.
/// Invalidate its restart without waiting for it to finish.
pub(crate) fn cancel(timer: *mut Timer) {
    locked(|queue| queue.remove(timer));
}

/// Called after external producers have stopped, outside the display locks.
pub(crate) fn drain(timer: *mut Timer) {
    let running = locked(|queue| {
        queue.remove(timer);
        if queue.running == timer {
            queue.draining = true;
            true
        } else {
            false
        }
    });
    if running {
        wait_timer_until(None, || locked(|queue| queue.running != timer));
    }
}

/// # Safety
/// The caller retains the controller containing this timer.
pub(crate) unsafe fn timing(timer: *const Timer) -> (i64, i64) {
    // SAFETY: The lock serializes the deadline and interval with rearming.
    locked(|_| unsafe { ((*timer).deadline as i64, (*timer).interval as i64) })
}

/// Start once before registering any display controller.
pub fn init() -> Result<(), i32> {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED
        .get_or_try_init(|| {
            if !worker::can_block_current() {
                return Err(-EAGAIN);
            }
            let mut name = String::new();
            name.try_reserve_exact(10).map_err(|_| -ENOMEM)?;
            name.push_str("drm-vblank");
            worker::spawn(name, Box::new(worker))
        })
        .map(|_| ())
}

fn worker() {
    loop {
        let generation = GENERATION.load(Ordering::Acquire);
        match locked(|queue| queue.next(clock::now_ns())) {
            Dispatch::Sleep(deadline) => {
                let timeout = deadline.map(|edge| edge.saturating_sub(clock::now_ns()));
                wait_timer_until(timeout, || GENERATION.load(Ordering::Acquire) != generation);
            }
            Dispatch::Run(timer, callback) => {
                let repeat = {
                    #[cfg(any(not(test), axtest))]
                    let _guard = PreemptGuard::new();
                    // SAFETY: Dispatch recorded the active timer before unlocking.
                    // Teardown waits for finish and callbacks run without the queue lock.
                    unsafe { callback(timer) }
                };
                if locked(|queue| queue.finish(repeat)) {
                    notify_timer_waiters();
                }
            }
        }
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::*;

    #[test]
    fn a_late_frame_keeps_phase_and_cancellation_wins_over_restart() {
        let mut queue = Queue::new();
        let mut timer = Timer {
            deadline: 100,
            interval: 50,
            callback: Some(|_| true),
            ..Default::default()
        };
        let node = &raw mut timer;
        // SAFETY: This fixture keeps the inactive timer alive through dispatch.
        unsafe { queue.insert(node) };
        assert!(matches!(queue.next(265), Dispatch::Run(p, _) if p == node));
        queue.finish(true);
        assert!(matches!(queue.next(299), Dispatch::Sleep(Some(300))));
        assert!(matches!(queue.next(300), Dispatch::Run(p, _) if p == node));
        queue.remove(node);
        queue.finish(true);
        assert!(matches!(queue.next(350), Dispatch::Sleep(None)));
    }
}
