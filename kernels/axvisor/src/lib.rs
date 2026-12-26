//! Axvisor kernel and its platform-independent support code.

extern crate alloc;

#[cfg(all(target_env = "musl", feature = "net"))]
pub use ax_net as net;
/// Hardware interfaces used by the kernel runtime.
#[cfg(target_env = "musl")]
pub use ax_plat as platform;
#[cfg(target_env = "musl")]
pub use ax_plat::boot::{PrimaryBoot, SecondaryBoot};
#[cfg(all(target_env = "musl", feature = "smp"))]
pub use ax_runtime::start_secondary;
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

/// Starts the host runtime and runs an application that owns guest startup.
///
/// The application can initialize its backend and then call
/// [`backend::boot_guests`] before entering its management loop. Returning
/// from the application shuts down the platform.
#[cfg(all(target_env = "musl", feature = "runtime"))]
pub fn start(boot: PrimaryBoot, application: impl FnOnce()) -> ! {
    ax_runtime::start(boot, ax_runtime::RootPolicy::Deferred, application)
}

/// Initializes the host runtime and dispatches the platform binary's Rust entry.
#[cfg(all(target_env = "musl", feature = "std-compat"))]
pub fn start_std(boot: PrimaryBoot) -> ! {
    start(boot, ax_std::os::libc_compat::run_main)
}

/// Bootstrap and management interfaces for a platform-supplied guest backend.
pub mod backend;
pub mod builtin;

/// Line-safe guest output, host-log backlog, and fixed console transport.
pub mod console_mux;

/// Filesystem operations backing the Axvisor shell commands.
pub mod shell_fs;

mod startup;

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
