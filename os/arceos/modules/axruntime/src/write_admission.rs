//! User file-write admission for terminal handoffs.
//!
//! A handoff that can discard dirty cache pages freezes write admission
//! first, so a user write can no longer return success for data that would be
//! lost. The gate is unconditional: the syscall layer checks it in every
//! build, while only the terminal handoff paths ever freeze it.

use core::sync::atomic::{AtomicBool, Ordering};

static WRITE_ADMISSION_FROZEN: AtomicBool = AtomicBool::new(false);

/// Whether user file writes must be rejected with `EROFS`.
pub fn write_admission_frozen() -> bool {
    WRITE_ADMISSION_FROZEN.load(Ordering::Acquire)
}

/// Freezes user file-write admission before an irreversible handoff step.
pub fn freeze_write_admission() {
    WRITE_ADMISSION_FROZEN.store(true, Ordering::Release);
}

/// Restores write admission when a handoff attempt aborts before commit.
pub fn unfreeze_write_admission() {
    WRITE_ADMISSION_FROZEN.store(false, Ordering::Release);
}
