//! Primary and secondary CPU entry points.

mod init;

use core::marker::PhantomData;

#[cfg(feature = "smp")]
use ax_plat::boot::SecondaryBoot;
use ax_plat::{ExportedPlatform, boot::PrimaryBoot};
use init::start_init;
pub use init::{init, init_candidates};

/// A Starry kernel bound to the final image's exported platform.
pub struct Kernel<P: ExportedPlatform> {
    boot: PrimaryBoot,
    platform: PhantomData<fn() -> P>,
}

impl<P: ExportedPlatform> Kernel<P> {
    /// Takes ownership of the prepared primary CPU's boot token.
    pub fn new(boot: PrimaryBoot) -> Self {
        Self {
            boot,
            platform: PhantomData,
        }
    }

    /// Boots Linux userspace and starts the first process from the selected root.
    pub fn run(self) -> ! {
        self.run_with_pre_init(|| {})
    }

    /// Runs board initialization once after mounting the root filesystem and
    /// before launching the first process. The hook runs in task context.
    pub fn run_with_pre_init(self, init: impl FnOnce()) -> ! {
        ax_runtime::start(
            self.boot,
            ax_runtime::RootPolicy::EarlyUserspace,
            move || {
                init();
                start_init();
            },
        )
    }

    /// Boots with a syscall handler supplied by the calling platform.
    /// The handler is published before the first userspace thread is created.
    pub fn run_with_syscall_handler(self, handler: crate::user_abi::SyscallHandler) -> ! {
        self.run_with_pre_init(move || crate::user_abi::linux::install(handler))
    }

    /// Consumes the released secondary CPU's boot token and joins scheduling.
    #[cfg(feature = "smp")]
    pub fn start_secondary(boot: SecondaryBoot) -> ! {
        ax_runtime::start_secondary(boot)
    }
}
