#![no_std]

#[cfg_attr(any(not(target_arch = "riscv32"), feature = "esp-idf"), macro_use)]
extern crate ax_plat;
#[cfg(not(target_arch = "riscv32"))]
#[macro_use]
extern crate log;

mod epoch;
pub use epoch::try_init_epoch_offset;

#[cfg(any(not(target_arch = "riscv32"), feature = "esp-idf"))]
mod generic_timer;
#[cfg(any(not(target_arch = "riscv32"), feature = "esp-idf"))]
use somehal::timer as hardware_timer;
#[cfg(any(not(target_arch = "riscv32"), feature = "esp-idf"))]
mod init;

/// Installs the CPU-local register after the boot owner has frozen the typed layout.
///
/// # Safety
/// The calling hart must be the offline CPU identified by `index`, with IRQs masked.
#[cfg(any(not(target_arch = "riscv32"), feature = "esp-idf"))]
unsafe fn bind_boot_cpu(index: cpu_local::CpuIndex) -> Result<(), ax_percpu::PerCpuError> {
    let area = ax_percpu::area(index)?.cpu_area()?;
    // SAFETY: The caller owns this hart's initial register installation.
    unsafe { cpu_local::install_cpu_area(area) }?;
    Ok(())
}

core::cfg_select! {
    target_arch = "riscv32" => {
        #[cfg(feature = "esp-idf")]
        mod riscv32;

        pub fn boot_stack_bounds(cpu_id: usize) -> (ax_memory_addr::VirtAddr, usize) {
            unsafe extern "C" {
                static __stack_bottom: u8;
                static __stack_top: u8;
            }
            let start = (&raw const __stack_bottom).addr();
            if cpu_id == 0 {
                (start.into(), (&raw const __stack_top).addr() - start)
            } else {
                (0.into(), 0)
            }
        }
    }
    _ => {
        extern crate alloc;
        extern crate ax_driver as _;
        mod boot;
        mod console;
        mod cpu;
        pub mod drivers;
        mod irq;
        mod mem;
        mod platform;
        mod power;
        pub use boot::{
            Initramfs, InitramfsRange, InitramfsReclaim, boot_entropy, boot_stack_bounds, bootargs,
            initramfs_range, take_initramfs_range,
        };
        pub use somehal::{ExecutionSnapshot, HandoffError, PhysicalRange};
        pub fn ipi_irq() -> ax_plat::irq::IrqId {
            somehal::irq::ipi_irq()
        }
    }
}
