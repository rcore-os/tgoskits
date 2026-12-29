//! An ArceOS kernel linked into a platform's executable.
//!
//! The final image exports a [`platform::Platform`](trait@platform::Platform) and passes the prepared
//! primary CPU's boot token to [`Kernel::new`].

#![no_std]

use core::marker::PhantomData;

pub use ax_alloc as memory;
#[cfg(feature = "drivers")]
pub use ax_driver as driver;
#[cfg(feature = "fs")]
pub use ax_fs_ng as fs;
#[cfg(feature = "display")]
pub use ax_graphics as graphics;
#[cfg(feature = "input")]
pub use ax_input as input;
pub use ax_irq as irq;
pub use ax_log::{ax_print, ax_println};
#[cfg(feature = "paging")]
pub use ax_mm as mm;
#[cfg(feature = "net")]
pub use ax_net_runtime as net;
pub use ax_percpu as percpu;
pub use ax_plat as platform;
pub use ax_plat::boot::{PrimaryBoot, SecondaryBoot};
#[cfg(feature = "drivers")]
pub use ax_runtime::{console, serial};
pub use ax_runtime::{diagnostics, emergency_console, task, terminate, thread};
#[cfg(feature = "std-compat")]
pub use ax_std as std;
pub use ax_time as time;
#[cfg(feature = "builtin-arch")]
pub use axplat_arch as builtin_arch;
pub use cpu_local;

/// An ArceOS kernel bound to the final image's exported platform.
pub struct Kernel<P: platform::ExportedPlatform> {
    boot: PrimaryBoot,
    platform: PhantomData<fn() -> P>,
}

impl<P: platform::ExportedPlatform> Kernel<P> {
    /// Takes ownership of the prepared primary CPU's boot token.
    pub fn new(boot: PrimaryBoot) -> Self {
        Self {
            boot,
            platform: PhantomData,
        }
    }

    /// Runs the application once shared services are ready.
    /// Returning drains the console and shuts down the platform.
    pub fn run(self, application: impl FnOnce()) -> ! {
        ax_runtime::start(self.boot, ax_runtime::RootPolicy::Automatic, application)
    }

    /// Enters the compiler-generated startup routine, which initializes the
    /// standard library before invoking the final image's Rust `main`.
    #[cfg(feature = "std-compat")]
    pub fn run_rust_main(self) -> ! {
        self.run(ax_std::os::libc_compat::run_main)
    }

    /// Consumes the released secondary CPU's boot token and joins scheduling.
    #[cfg(feature = "smp")]
    pub fn start_secondary(boot: SecondaryBoot) -> ! {
        ax_runtime::start_secondary(boot)
    }
}
