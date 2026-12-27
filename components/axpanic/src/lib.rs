// Copyright 2025 The Axvisor Team
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Global panic ownership, backtrace claiming, and oops-path tracking.

#![no_std]

#[cfg(test)]
extern crate std;

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const PANIC_CPU_INVALID: usize = usize::MAX;

static PANIC_CPU: AtomicUsize = AtomicUsize::new(PANIC_CPU_INVALID);
static PANIC_BACKTRACE_USED: AtomicBool = AtomicBool::new(false);
static OOPS_IN_PROGRESS: AtomicUsize = AtomicUsize::new(0);

/// Classifies how the current CPU is entering the panic path.
///
/// `Primary` means this CPU won ownership of the panic main path.
/// `Recursive` means the same CPU re-entered panic while already owning it.
/// `Concurrent` means another CPU already owns the panic main path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PanicDisposition {
    /// This CPU claimed the global panic main path.
    Primary,
    /// This CPU re-entered panic after already claiming the main path.
    Recursive,
    /// Another CPU already owns the panic main path.
    Concurrent,
}

/// RAII guard marking an oops or panic-like scope as active until drop.
#[must_use]
pub struct OopsGuard;

impl OopsGuard {
    fn new() -> Self {
        OOPS_IN_PROGRESS.fetch_add(1, Ordering::Release);
        Self
    }
}

impl Drop for OopsGuard {
    fn drop(&mut self) {
        OOPS_IN_PROGRESS.fetch_sub(1, Ordering::Release);
    }
}

/// Claims or observes the global panic state for the current CPU.
pub fn enter_panic(current_cpu: usize) -> PanicDisposition {
    match PANIC_CPU.compare_exchange(
        PANIC_CPU_INVALID,
        current_cpu,
        Ordering::AcqRel,
        Ordering::Acquire,
    ) {
        Ok(_) => PanicDisposition::Primary,
        Err(owner_cpu) if owner_cpu == current_cpu => PanicDisposition::Recursive,
        Err(_) => PanicDisposition::Concurrent,
    }
}

/// Returns whether the caller should emit a panic-path backtrace now.
///
/// This is `true` only for the first panic-path caller that attempts to emit a
/// backtrace. The flag is claimed before running the backtrace logic so
/// recursive panics or nested failures during unwinding cannot repeatedly
/// re-enter the same complex path.
pub fn should_emit_panic_backtrace() -> bool {
    PANIC_BACKTRACE_USED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

/// Returns whether the current system is already in an oops/panic-like path.
///
/// This is intended as a conservative global hint for output and debug paths to
/// avoid complex or lock-heavy behavior while the kernel is unwinding a fatal
/// path.
pub fn oops_in_progress() -> bool {
    OOPS_IN_PROGRESS.load(Ordering::Acquire) != 0
}

/// Marks the current scope as running inside an oops/panic-like path.
pub fn enter_oops() -> OopsGuard {
    OopsGuard::new()
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn reset_state() {
        PANIC_CPU.store(PANIC_CPU_INVALID, Ordering::Release);
        PANIC_BACKTRACE_USED.store(false, Ordering::Release);
        OOPS_IN_PROGRESS.store(0, Ordering::Release);
    }

    #[test]
    fn panic_owner_disposition() {
        let _guard = TEST_LOCK.lock().unwrap();
        reset_state();

        assert_eq!(enter_panic(0), PanicDisposition::Primary);
        assert_eq!(enter_panic(0), PanicDisposition::Recursive);
        assert_eq!(enter_panic(1), PanicDisposition::Concurrent);
    }

    #[test]
    fn panic_backtrace_claimed_once() {
        let _guard = TEST_LOCK.lock().unwrap();
        reset_state();

        assert!(should_emit_panic_backtrace());
        assert!(!should_emit_panic_backtrace());
    }

    #[test]
    fn oops_guard_tracks_nested_scopes() {
        let _guard = TEST_LOCK.lock().unwrap();
        reset_state();

        assert!(!oops_in_progress());
        {
            let _outer = enter_oops();
            assert!(oops_in_progress());
            {
                let _inner = enter_oops();
                assert!(oops_in_progress());
            }
            assert!(oops_in_progress());
        }
        assert!(!oops_in_progress());
    }
}
