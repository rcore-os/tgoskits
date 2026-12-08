//! OS-independent task scheduling primitives.
//!
//! The crate owns no global scheduler state. Operating systems create an explicit
//! [`runtime::TaskSystem`] and one pinned [`runtime::cpu::CpuLocal`] object for every online CPU.

#![no_std]
#![feature(allocator_ext)]

extern crate alloc;
extern crate self as ax_task;

#[cfg(any(test, all(feature = "host-test", not(target_os = "none"))))]
extern crate std;

#[cfg(target_has_atomic = "64")]
use core::sync::atomic::AtomicU64;

#[cfg(not(target_has_atomic = "64"))]
use portable_atomic::AtomicU64;

pub mod executor;

pub mod runtime;

pub mod sync;

pub mod thread;

pub mod diagnostics;
pub mod sched;
pub mod time;

/// Updates a 64-bit scheduler word, retaining the ordering of the caller's transaction.
fn update_u64(
    word: &AtomicU64,
    set: core::sync::atomic::Ordering,
    fetch: core::sync::atomic::Ordering,
    update: impl FnMut(u64) -> Option<u64>,
) -> Result<u64, u64> {
    #[cfg(target_has_atomic = "64")]
    {
        word.try_update(set, fetch, update)
    }
    #[cfg(not(target_has_atomic = "64"))]
    {
        word.fetch_update(set, fetch, update)
    }
}
