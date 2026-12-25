//! CPU counters and built-in comparator capabilities for the selected target.

pub use crate::arch::current::timer::*;

/// Allows the boot timer IRQ to be unmasked after its handler is registered.
#[cfg(not(all(target_arch = "riscv32", feature = "esp32p4-clic")))]
pub fn allow_boot_timer_irq() {}
