//! OS-independent task scheduling primitives.
//!
//! The crate owns no global scheduler state. Operating systems create an explicit
//! [`runtime::TaskSystem`] and one pinned [`runtime::cpu::CpuLocal`] object for every online CPU.

#![no_std]
#![feature(allocator_ext)]

#[cfg(all(target_arch = "riscv32", not(feature = "rv32-single-hart")))]
compile_error!("RV32 ax-task requires the explicit rv32-single-hart atomic profile");
#[cfg(all(target_arch = "riscv32", feature = "smp"))]
compile_error!("RV32 single-hart atomics cannot be combined with SMP");

pub(crate) mod atomic {
    #[cfg(not(target_arch = "riscv32"))]
    pub use core::sync::atomic::AtomicU64;

    #[cfg(target_arch = "riscv32")]
    pub use portable_atomic::AtomicU64;

    #[cfg(target_arch = "riscv32")]
    pub(crate) trait AtomicU64UpdateExt {
        fn try_update(
            &self,
            set_order: core::sync::atomic::Ordering,
            fetch_order: core::sync::atomic::Ordering,
            f: impl FnMut(u64) -> Option<u64>,
        ) -> Result<u64, u64>;
    }

    #[cfg(target_arch = "riscv32")]
    impl AtomicU64UpdateExt for AtomicU64 {
        fn try_update(
            &self,
            set_order: core::sync::atomic::Ordering,
            fetch_order: core::sync::atomic::Ordering,
            f: impl FnMut(u64) -> Option<u64>,
        ) -> Result<u64, u64> {
            self.fetch_update(set_order, fetch_order, f)
        }
    }
}

extern crate alloc;
extern crate self as ax_task;

#[cfg(any(test, all(feature = "host-test", not(target_os = "none"))))]
extern crate std;

pub mod executor;

pub mod runtime;

pub mod sync;

pub mod thread;

pub mod diagnostics;
pub mod sched;
pub mod time;
