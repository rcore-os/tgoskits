//! Architecture-specific checks sharing one real-kernel runtime boot.

#![cfg_attr(target_os = "none", no_std)]
#![no_main]

use ax_runtime as _;
use ax_std as _;
use axvm as _;

#[cfg(target_arch = "aarch64")]
#[path = "vcpu-runtime/aarch64/mod.rs"]
mod aarch64;

// The RISC-V cases are registered beside the private RFENCE, PLIC and IMSIC implementations.
#[cfg(target_arch = "riscv64")]
#[axtest::tests]
mod tests {}

#[cfg(target_arch = "aarch64")]
mod support;

axplat_dyn::default_platform!(Machine);

#[axplat_dyn::primary_cpu]
fn start_primary(boot: ax_plat::boot::PrimaryBoot) -> ! {
    ax_runtime::start(
        boot,
        ax_runtime::RootPolicy::Deferred,
        ax_std::os::libc_compat::run_main,
    )
}

#[axplat_dyn::secondary_cpu]
fn start_secondary(boot: ax_plat::boot::SecondaryBoot) -> ! {
    ax_runtime::start_secondary(boot)
}
