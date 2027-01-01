//! Dynamic platform runtime backed by `somehal` boot services.
//!
//! This crate adapts the `ax_plat` interface to a hardware description
//! discovered at boot and exposes initialization, timer, IRQ, and resource
//! helpers for dynamically configured platforms.

#![no_std]

extern crate alloc;
extern crate axplat_arch as _;

#[macro_use]
extern crate log;

mod boot;
mod console;
mod cpu;
mod drivers;
mod generic_timer;
mod init;
mod irq;
mod mem;
mod platform;
mod power;
#[cfg(all(target_arch = "riscv64", not(feature = "thead-mae")))]
mod sifive_ccache;

/// Binds the primary CPU callback. When this platform enables SMP, the same
/// Rust module must also declare its `#[axplat_dyn::secondary_cpu]` callback.
pub use ax_plat::__private::primary_cpu;
/// Binds the secondary CPU callback in the primary callback's Rust module.
/// Without platform SMP, the entire annotated function is discarded.
pub use ax_plat::__private::secondary_cpu;
pub use boot::BootResources;
pub use console::Console;
pub use cpu::CpuTopology;
pub use generic_timer::Timer;
pub use init::Initialization;
pub use irq::InterruptController;
pub use mem::Memory;
pub use platform::BoardInfo;
pub use power::Power;

#[doc(hidden)]
pub mod __entry {
    #[cfg(feature = "smp")]
    pub use {crate::boot::start_secondary, somehal::smp::PerCpuMeta};

    pub use crate::boot::start_primary;
}

#[doc(hidden)]
pub mod __private {
    pub use ax_plat as platform;
}

/// Declares a local machine using all nine built-in dynamic board providers.
///
/// Images with a custom provider should write their own `#[platform::export]`
/// implementation instead. Either selection is used once per final image.
#[macro_export]
macro_rules! default_platform {
    ($machine:ident $(,)?) => {
        struct $machine;

        use $crate as __axplat_dyn_providers;
        use $crate::__private::platform as __axplat_dyn_platform;

        #[__axplat_dyn_platform::export]
        impl __axplat_dyn_platform::Platform for $machine {
            type Boot = __axplat_dyn_providers::BootResources;
            type Memory = __axplat_dyn_providers::Memory;
            type Console = __axplat_dyn_providers::Console;
            type Timer = __axplat_dyn_providers::Timer;
            type Interrupts = __axplat_dyn_providers::InterruptController;
            type Power = __axplat_dyn_providers::Power;
            type CpuTopology = __axplat_dyn_providers::CpuTopology;
            type Initialization = __axplat_dyn_providers::Initialization;
            type Info = __axplat_dyn_providers::BoardInfo;
        }
    };
}

pub use somehal::boot_resources;
