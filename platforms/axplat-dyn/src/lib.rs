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
#[doc(hidden)]
pub use somehal::console::deferred_boot_console_failure;
pub use somehal::{
    ExecutionSnapshot, FirmwareScanout, HandoffError, PhysicalRange, boot_resources,
    draw_early_display, initial_wb_root_retired, retire_early_display, take_early_display,
};

/// Returns the framework IRQ number used for inter-processor interrupts.
pub fn ipi_irq() -> ax_plat::irq::IrqId {
    somehal::irq::ipi_irq()
}

/// Reports whether the selected platform backend executes data-cache
/// maintenance for [`somehal::cache::dcache_range`] requests instead of
/// completing them with a barrier alone.
///
/// AArch64 reports `true`: `someboot` forwards the virtual range to the
/// architecture data-cache instructions that reach the point of coherency.
/// RISC-V reports `true` only when this crate enables `thead-mae`, which selects
/// the T-Head physical-address cache instructions implemented by `someboot` and
/// `ax-cpu`. Every other backend currently completes the request with a fence
/// and reports `false`, including CPUs that implement cache instructions this
/// backend never issues on the caller's behalf.
///
/// The answer covers the maintenance backend only. It does not prove that a
/// device attached to the range is cache-incoherent, that the caller's address
/// is reachable by the issued instruction, that the caller owns every
/// intersected cache line, or that a virtual range maps to physically
/// contiguous memory; callers remain responsible for those transfer
/// preconditions.
pub fn has_dma_cache_maintenance() -> bool {
    #[cfg(target_arch = "aarch64")]
    {
        true
    }
    #[cfg(target_arch = "riscv64")]
    {
        cfg!(feature = "thead-mae")
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "riscv64")))]
    {
        false
    }
}

/// Reports host archive pages transferred to the general allocator.
pub use somehal::reclaimed_initramfs;
