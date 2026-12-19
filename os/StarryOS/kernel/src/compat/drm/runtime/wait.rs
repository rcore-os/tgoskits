// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Predicate waits backed by the host scheduler and a monotonic clock.

#[cfg(any(not(test), axtest))]
pub(in crate::compat::drm) use super::native_wait::{wait_timeout_until as park, wake_all};
#[cfg(all(test, not(axtest)))]
pub(crate) use crate::compat::drm::test_support::{
    host_wait_timeout_until as park, host_wake_all as wake_all,
};
pub const TASK_INTERRUPTIBLE: u32 = 1;

/// Linux `msleep()` backed by the task timer; if called outside a sleepable
/// task context, retain the requested minimum delay via cooperative polling.
pub fn msleep(milliseconds: u32) {
    if milliseconds == 0 {
        return;
    }
    let nanos = u64::from(milliseconds).saturating_mul(1_000_000);
    let predicate = || false;
    let _ = wait_timeout_until(Some(nanos), &predicate);
}
/// Wait until a condition becomes true or its monotonic deadline expires.
/// Return true on timeout, matching Linux `wait_for()` call sites.
pub fn wait_timeout_until(timeout_ns: Option<u64>, ready: &dyn Fn() -> bool) -> bool {
    if crate::compat::drm::runtime::worker::can_block_current() {
        park(timeout_ns, ready)
    } else {
        let deadline = timeout_ns
            .map(|timeout| crate::compat::drm::runtime::clock::now_ns().saturating_add(timeout));
        loop {
            if ready() {
                return false;
            }
            if deadline
                .is_some_and(|deadline| crate::compat::drm::runtime::clock::now_ns() >= deadline)
            {
                return true;
            }
            crate::compat::drm::runtime::clock::relax();
        }
    }
}

/// Wait for `ready` or until the optional timeout. Returns true only when the
/// predicate is true at the final check; false means it was false at that
/// check, which can happen if a transient condition cleared after a wake or if
/// the wait timed out. Callers must recheck their predicate before acting.
pub fn wait_until_ready(timeout_ns: Option<u64>, ready: &dyn Fn() -> bool) -> bool {
    if ready() {
        return true;
    }
    let _ = wait_timeout_until(timeout_ns, ready);
    ready()
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use core::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn wait_until_ready_reports_a_transient_condition_clearing() {
        let checks = AtomicUsize::new(0);
        let transient = || checks.fetch_add(1, Ordering::Relaxed) == 1;

        // The initial check sees false; the wait observes true; the final
        // check sees that the condition has already cleared.
        assert!(!wait_until_ready(None, &transient));
        assert_eq!(checks.load(Ordering::Relaxed), 3);
    }
}
