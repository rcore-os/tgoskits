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
pub use somehal::{ExecutionSnapshot, HandoffError, PhysicalRange};
pub fn ipi_irq() -> ax_plat::irq::IrqId {
    somehal::irq::ipi_irq()
}

/// Resolves the boot console against assigned runtime serial numbers.
pub use console::console_device_id_with_serial_index;
