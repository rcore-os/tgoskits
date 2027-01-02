//! Axvisor kernel and its platform-independent support code.

extern crate alloc;

#[cfg(all(target_env = "musl", feature = "runtime"))]
use core::marker::PhantomData;

#[cfg(all(target_env = "musl", feature = "net"))]
pub use ax_net as net;
/// Hardware interfaces used by the kernel runtime.
#[cfg(target_env = "musl")]
pub use ax_plat as platform;
#[cfg(target_env = "musl")]
pub use ax_plat::boot::{PrimaryBoot, SecondaryBoot};
#[cfg(all(target_env = "musl", feature = "std-compat"))]
pub use ax_std as std_compat;
#[cfg(all(target_env = "musl", feature = "runtime"))]
pub use {
    ax_alloc as memory, ax_driver as driver, ax_fs_ng as fs, ax_irq as irq,
    ax_log::{ax_print, ax_println},
    ax_mm as mm, ax_percpu as percpu,
    ax_runtime::{console, diagnostics, emergency_console, serial, task, terminate, thread},
    ax_time as time, cpu_local,
};

/// An Axvisor kernel bound to the final image's exported platform.
#[cfg(all(target_env = "musl", feature = "runtime"))]
pub struct Kernel<P: platform::ExportedPlatform> {
    boot: PrimaryBoot,
    platform: PhantomData<fn() -> P>,
}

#[cfg(all(target_env = "musl", feature = "runtime"))]
impl<P: platform::ExportedPlatform> Kernel<P> {
    /// Takes ownership of the prepared primary CPU's boot token.
    pub fn new(boot: PrimaryBoot) -> Self {
        Self {
            boot,
            platform: PhantomData,
        }
    }

    /// Runs the host application, which owns root preparation and guest startup.
    ///
    /// The application can initialize its backend and call
    /// [`backend::boot_guests`] before entering its management loop.
    /// Returning from the application shuts down the platform.
    pub fn run(self, application: impl FnOnce()) -> ! {
        ax_runtime::start(self.boot, ax_runtime::RootPolicy::Deferred, application)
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

/// Bootstrap and management interfaces for a platform-supplied guest backend.
pub mod backend;
pub mod builtin;

/// Line-safe guest output, host-log backlog, and fixed console transport.
pub mod console_mux;

/// Filesystem operations backing the Axvisor shell commands.
pub mod shell_fs;

#[cfg(all(target_env = "musl", feature = "memory-trace"))]
mod trace_file;

cfg_select! {
    all(target_env = "musl", feature = "axvm", not(axtest)) => {
        // The kernel and its standalone axtest harness share the module sources.
        extern crate self as axvisor;

        #[macro_use]
        extern crate log;

        mod banner;
        mod config;
        #[cfg(feature = "web")]
        mod control;
        mod guest_console;
        mod guest_cpufreq;
        mod guest_images;
        mod manager;
        #[cfg(feature = "net")]
        mod net_uplink;
        mod run;
        mod shell;
        mod sync;
        mod vm_pool;

        pub use run::run;
    }
    _ => {}
}
