//! Official implementations of the TGOSKits processor contracts.

#![no_std]

ax_plat::arch::bind_native_backend! {
    mod capabilities;
    #[cfg(target_arch = "x86_64")]
    mod cpu_trap_storage;
    mod local;
    #[cfg(feature = "uspace")]
    mod user_mmu;
}

mod cpu_diagnostics;
#[cfg(any(
    target_arch = "x86_64",
    target_arch = "riscv32",
    target_arch = "riscv64"
))]
mod entry_layout;
mod stage_one;

pub mod context;
pub use ax_cpu::registers;
#[cfg(all(target_arch = "aarch64", feature = "pmu"))]
pub mod pmu;
pub mod trap;

// Target-specific interfaces used at architecture-sensitive kernel boundaries.
#[cfg(all(target_arch = "aarch64", feature = "hv"))]
pub use ax_cpu::mmu::El2 as KernelMmu;
#[cfg(not(all(target_arch = "aarch64", feature = "hv")))]
pub use ax_cpu::mmu::Native as KernelMmu;
#[cfg(feature = "uspace")]
pub use ax_cpu::user;
#[cfg(feature = "hv")]
pub use ax_cpu::virtualization;
pub use ax_cpu::{MemoryAddr, PhysAddr, VirtAddr, capability, kernel_access, mmu, paging};
