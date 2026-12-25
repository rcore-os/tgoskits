//! CPU-local interrupt control.

pub use crate::arch::current::interrupt::*;

/// Restores any architecture interrupt level that stays active until `mret`.
///
/// ESP32-P4 CLIC blocks the current and lower levels until `mret`; callers
/// invoke this after the hard-IRQ handler and before IRQ-return scheduling.
/// Architectures without that constraint compile this as a no-op.
#[inline(always)]
pub fn restore_irq_level() {
    #[cfg(all(target_arch = "riscv32", feature = "esp32p4-clic"))]
    // SAFETY: callers are the M-mode interrupt dispatch path with interrupts
    // masked and the interrupted trap CSRs still installed.
    unsafe {
        crate::arch::current::interrupt::restore_clic_irq_level();
    }
}
