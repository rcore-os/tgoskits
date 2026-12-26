//! Primary and secondary CPU entry points.

mod init;

use init::start_init;
pub use init::{init, init_candidates};

/// Boots the kernel and starts the first user process from the selected root.
pub fn start(boot: ax_plat::boot::PrimaryBoot) -> ! {
    ax_runtime::start(boot, ax_runtime::RootPolicy::EarlyUserspace, start_init)
}

/// Boots Starry with a syscall handler supplied by the calling platform.
///
/// The handler is published before the first userspace thread is created.
pub fn start_with_syscall_handler(
    boot: ax_plat::boot::PrimaryBoot,
    handler: crate::user_abi::SyscallHandler,
) -> ! {
    ax_runtime::start(boot, ax_runtime::RootPolicy::EarlyUserspace, move || {
        crate::user_abi::linux::install(handler);
        start_init();
    })
}

/// Initializes a secondary CPU and enters the runtime scheduler.
#[cfg(feature = "smp")]
pub fn start_secondary(boot: ax_plat::boot::SecondaryBoot) -> ! {
    ax_runtime::start_secondary(boot)
}
