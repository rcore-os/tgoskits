// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Small Linux wait helpers backed by the native task runtime.
//!
//! DRM synchronization objects own their `ax_task::sync::WaitQueue`; this
//! module intentionally contains no subsystem-wide waiter or wake-all service.

pub const TASK_INTERRUPTIBLE: u32 = 1;

/// Sleep for at least `milliseconds` on the scheduler's monotonic timer.
pub fn msleep(milliseconds: u32) {
    if milliseconds == 0 {
        return;
    }
    let nanos = u64::from(milliseconds).saturating_mul(1_000_000);
    if crate::compat::drm::runtime::worker::can_block_current() {
        let _ = crate::compat::drm::runtime::worker::sleep_ns(nanos);
        return;
    }
    let deadline = crate::compat::drm::runtime::clock::now_ns().saturating_add(nanos);
    while crate::compat::drm::runtime::clock::now_ns() < deadline {
        crate::compat::drm::runtime::clock::relax();
    }
}
