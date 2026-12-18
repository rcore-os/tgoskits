//! Timer controller driver interface for per-CPU timer devices.

#![no_std]

extern crate alloc;

use alloc::boxed::Box;

pub use rdif_base::{DriverGeneric, irq::*};

/// Type-erased, heap-allocated timer controller.
pub type Hardware = Box<dyn Interface>;
/// Type-erased, heap-allocated per-CPU timer interface.
pub type HardwareCPU = Box<dyn InterfaceCPU>;

/// Timer controller interface that creates per-CPU timer handles.
pub trait Interface: DriverGeneric {
    /// Returns a timer interface for the current CPU.
    fn get_current_cpu(&mut self) -> Box<dyn InterfaceCPU>;
}

/// Thread-safe operations on a per-CPU timer device.
pub trait InterfaceCPU: Send + Sync {
    /// Sets the timer's compare or reload value to `ticks` counter ticks.
    fn set_timeval(&self, ticks: u64);
    /// Returns the current monotonic counter value in hardware ticks.
    fn current_ticks(&self) -> u64;
    /// Returns the counter frequency in ticks per second.
    fn tick_hz(&self) -> u64;
    /// Enables or disables timer interrupt generation.
    fn set_irq_enable(&self, enable: bool);
    /// Reports whether the timer interrupt condition is currently asserted.
    fn get_irq_status(&self) -> bool;
    /// Returns the interrupt configuration for this timer.
    fn irq(&self) -> IrqConfig;
}
