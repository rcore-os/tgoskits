//! Dynamic platform runtime backed by `somehal` boot services.
//!
//! This crate adapts the `ax_plat` interface to a hardware description
//! discovered at boot and exposes initialization, timer, IRQ, and resource
//! helpers for dynamically configured platforms.

#![no_std]

extern crate alloc;
extern crate axplat_arch as _;

#[macro_use]
extern crate ax_plat;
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

#[doc(hidden)]
pub mod __entry {
    #[cfg(feature = "smp")]
    pub use {crate::boot::start_secondary, somehal::smp::PerCpuMeta};

    pub use crate::boot::start_primary;
}

pub use somehal::boot_resources;
