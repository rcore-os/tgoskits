//! Axvisor kernel and its platform-independent support code.

extern crate alloc;

/// Hardware interfaces used by the kernel runtime.
#[cfg(target_env = "musl")]
pub use ax_plat as platform;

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

        pub use ax_runtime::start_secondary;
        pub use run::{run, start_std};
    }
    _ => {}
}
