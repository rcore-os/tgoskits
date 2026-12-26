//! An ArceOS kernel linked into a platform's executable.
//!
//! The platform implements the contracts in [`platform`], prepares the
//! primary CPU and passes its boot token and the application to [`start`].

#![no_std]

pub use ax_alloc as memory;
pub use ax_irq as irq;
pub use ax_log::{ax_print, ax_println};
pub use ax_percpu as percpu;
pub use ax_plat as platform;
pub use ax_plat::boot::{PrimaryBoot, SecondaryBoot};
#[cfg(feature = "smp")]
pub use ax_runtime::start_secondary;
pub use ax_runtime::{diagnostics, emergency_console, task, terminate, thread};
pub use ax_time as time;
pub use cpu_local;
#[cfg(feature = "builtin-arch")]
extern crate axplat_arch as _;
#[cfg(feature = "drivers")]
pub use ax_driver as driver;
#[cfg(feature = "fs")]
pub use ax_fs_ng as fs;
#[cfg(feature = "paging")]
pub use ax_mm as mm;
#[cfg(feature = "net")]
pub use ax_net as net;
#[cfg(feature = "drivers")]
pub use ax_runtime::{console, serial};
#[cfg(feature = "std-compat")]
pub use ax_std as std;
#[cfg(feature = "builtin-arch")]
pub use axplat_arch as builtin_arch;

/// Runs the application on the primary CPU once shared services are ready.
/// Returning from the application drains the console and shuts down the platform.
pub fn start(boot: PrimaryBoot, application: impl FnOnce()) -> ! {
    ax_runtime::start(boot, ax_runtime::RootPolicy::Automatic, application)
}

/// Enters the compiler-generated Rust startup routine of the platform binary.
/// Its Rust `main` invokes the application library after standard library setup.
#[cfg(feature = "std-compat")]
pub fn start_std(boot: PrimaryBoot) -> ! {
    start(boot, || ax_std::os::libc_compat::__axstd_std_check_entry())
}
