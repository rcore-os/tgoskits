//! The core functionality of a monolithic kernel, including loading user
//! programs and managing processes.
//!
//! Published page tables have no external mutable escape hatch. Callers must
//! use the address-space mutation APIs, which own TLB invalidation and deferred
//! reclaim:
//!
//! ```compile_fail
//! fn bypass_mm_owner(aspace: &mut starry::mm::AddrSpace) {
//!     let _page_table = aspace.page_table_mut();
//! }
//! ```

#![no_std]
#![cfg_attr(
    all(feature = "linux", not(axtest)),
    feature(core_io, core_io_borrowed_buf)
)]
#![cfg_attr(all(feature = "linux", not(axtest)), feature(likely_unlikely))]
#![feature(allocator_ext, maybe_uninit_as_bytes)]
#![allow(missing_docs)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

extern crate alloc;
#[cfg(all(test, not(axtest)))]
extern crate std;

#[cfg(all(test, not(axtest)))]
mod host_alloc;

mod signal;
pub mod user_abi;

// The freestanding axtest target includes `root.rs` directly so that module-local
// tests and Linux kernel entry symbols are emitted exactly once. Keep the
// Linux kernel out of Cargo's implicit library dependency in that build.
#[cfg(all(feature = "linux", not(axtest)))]
include!("root.rs");

// Both startup paths need these services to install the CPU-local area,
// supply page tables and dispatch interrupts before user-mode entry.
pub use ax_alloc as memory;
pub use ax_irq as irq;
pub use ax_mm as paging;
pub use ax_percpu as percpu;
pub use ax_plat as platform;
pub use ax_plat::boot::PrimaryBoot;
#[cfg(feature = "smp")]
pub use ax_plat::boot::SecondaryBoot;
pub use ax_time as clock;
pub use cpu_local;
