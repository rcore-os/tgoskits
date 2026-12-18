//! Dynamic platform runtime backed by `somehal` boot services.
//!
//! This crate adapts the `ax_plat` interface to a hardware description
//! discovered at boot and exposes initialization, timer, IRQ, and resource
//! helpers for dynamically configured platforms.

#![no_std]

extern crate alloc;
extern crate ax_driver as _;
extern crate somehal;

#[macro_use]
extern crate ax_plat;
#[allow(unused_imports)]
#[macro_use]
extern crate log;

mod boot;
mod console;
mod cpu;
/// Device probing and discovery for the dynamic platform.
pub mod drivers;
mod generic_timer;
mod init;
mod irq;
mod mem;
mod platform;
mod power;

pub use boot::{
    Initramfs, InitramfsRange, InitramfsReclaim, boot_entropy, boot_stack_bounds, bootargs,
    initramfs_range, take_initramfs_range,
};
pub use generic_timer::try_init_epoch_offset;
pub use someboot::kexec::complete_boot_takeover as complete_kexec_boot_takeover;
#[doc(hidden)]
pub use somehal::console::deferred_boot_console_failure;
pub use somehal::{ExecutionSnapshot, HandoffError, PhysicalRange, boot_resources};

/// Returns the framework IRQ number used for inter-processor interrupts.
pub fn ipi_irq() -> ax_plat::irq::IrqId {
    somehal::irq::ipi_irq()
}

/// Reports host archive pages transferred to the general allocator.
pub use somehal::reclaimed_initramfs;
