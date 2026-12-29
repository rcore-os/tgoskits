//! Per-CPU system tick driver interface.

#![no_std]

extern crate alloc;

use alloc::boxed::Box;

use rdif_base::def_driver;
pub use rdif_base::{DriverGeneric, KError, irq::*};

/// System tick provider interface implemented by platform drivers.
pub trait Interface: DriverGeneric {
    /// Creates a CPU-local handle to this system tick device for the current CPU.
    fn cpu_local(&mut self) -> local::Boxed;
}

/// CPU-local system tick operations and their boxed trait object.
pub mod local {
    use super::*;

    /// Thread-safe, heap-allocated CPU-local system tick interface.
    pub type Boxed = Box<dyn Interface>;

    /// Thread-safe operations on a CPU-local system tick device.
    pub trait Interface: Send + Sync {
        /// Sets the timer's compare or reload value to `ticks` counter ticks.
        fn set_timeval(&self, ticks: usize);
        /// Returns the current monotonic counter value in hardware ticks.
        fn current_ticks(&self) -> usize;
        /// Returns the counter frequency in ticks per second.
        fn tick_hz(&self) -> usize;
        /// Enables or disables timer interrupt generation.
        fn set_irq_enable(&self, enable: bool);
        /// Reports whether the timer interrupt condition is currently asserted.
        fn get_irq_status(&self) -> bool;
        /// Returns the interrupt configuration for this timer.
        fn irq(&self) -> IrqConfig;
    }
}

def_driver!(Systick, Interface);
