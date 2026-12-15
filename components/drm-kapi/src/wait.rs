// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Predicate waits backed by the host scheduler and a monotonic clock.

use crate::kernel_services::ProviderSlot;

/// Task-context sleep and wake operations supplied by the hosting scheduler.
/// `wait_timeout_until` returns true only when the deadline elapsed and the
/// predicate is still false. `wake_all` may wake unrelated predicates, which
/// are always rechecked before the caller proceeds.
pub struct WaitOps {
    pub wait_timeout_until: fn(timeout_ns: Option<u64>, ready: &dyn Fn() -> bool) -> bool,
    pub wake_all: fn(),
}

static WAIT_OPS: ProviderSlot<WaitOps> = ProviderSlot::new();

/// Install the native wait provider before the first blocking KAPI operation.
pub fn install_wait_ops(ops: &'static WaitOps) -> Result<(), &'static str> {
    WAIT_OPS.install(ops)
}

fn wait_ops() -> &'static WaitOps {
    #[cfg(test)]
    {
        static TEST_OPS: WaitOps = WaitOps {
            wait_timeout_until: test_wait_timeout_until,
            wake_all: || {},
        };
        let _ = WAIT_OPS.install(&TEST_OPS);
    }
    WAIT_OPS.require("wait")
}

/// Whether the host installed a scheduler wait provider.
pub fn wait_ops_installed() -> bool {
    WAIT_OPS.get().is_some()
}

#[cfg(test)]
fn test_wait_timeout_until(timeout_ns: Option<u64>, ready: &dyn Fn() -> bool) -> bool {
    let start = std::time::Instant::now();
    loop {
        if ready() {
            return false;
        }
        if timeout_ns.is_some_and(|timeout| start.elapsed().as_nanos() >= timeout as u128) {
            return true;
        }
        std::thread::yield_now();
    }
}

/// Wake all tasks blocked in host wait predicates. Waiters must recheck their
/// own conditions because notifications are intentionally shared.
pub fn wake_all() {
    (wait_ops().wake_all)();
}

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
    if crate::task_runtime::can_block_current() {
        (wait_ops().wait_timeout_until)(timeout_ns, ready)
    } else {
        let deadline = timeout_ns.map(|timeout| crate::clock::now_ns().saturating_add(timeout));
        loop {
            if ready() {
                return false;
            }
            if deadline.is_some_and(|deadline| crate::clock::now_ns() >= deadline) {
                return true;
            }
            crate::clock::relax();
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

#[cfg(test)]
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
