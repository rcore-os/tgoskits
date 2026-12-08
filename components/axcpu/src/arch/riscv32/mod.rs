#[cfg(feature = "context")]
#[macro_use]
mod macros;
pub(crate) mod asm;
pub(crate) mod registers {
    pub use super::super::riscv_registers::*;

    /// Returns the machine scratch register used for the kernel TLS CPU base.
    pub fn read_mscratch() -> usize {
        let base;
        // SAFETY: Reading the local M-mode CSR does not dereference its value.
        unsafe { core::arch::asm!("csrr {}, mscratch", out(reg) base, options(nostack)) };
        base
    }

    /// Installs the CPU-local scratch value before scheduling.
    ///
    /// # Safety
    /// The caller owns the IRQ-masked transition and retains the referenced CPU area.
    pub unsafe fn write_mscratch(value: usize) {
        // SAFETY: The caller owns this hart's scratch register.
        unsafe { core::arch::asm!("csrw mscratch, {}", in(reg) value, options(nostack)) };
    }
    #[cfg(kernel_tls)]
    pub use super::asm::{read_thread_pointer, write_thread_pointer};
}
pub(crate) mod interrupt {
    pub use super::asm::{
        disable_irqs, enable_irqs, halt, irqs_enabled, wait_for_irqs, wait_for_irqs_disabled,
    };
}
pub(crate) mod cache {
    pub use super::asm::flush_icache_all;
}
#[path = "../riscv64/barrier.rs"]
pub(crate) mod barrier;
pub(crate) mod boot;
pub(crate) mod context;
pub(crate) mod timer;
pub(crate) mod trap;

#[cfg(feature = "context")]
#[path = "../riscv/task.rs"]
mod task;
