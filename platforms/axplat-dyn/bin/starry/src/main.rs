#![no_std]
#![no_main]

extern crate alloc;
extern crate axplat_arch as _;

#[cfg(feature = "intel-ax210-probe")]
mod ax210;
#[cfg(feature = "se3588-mali")]
mod mali;
#[cfg(feature = "se3588-powerkey")]
mod power_key;

use starry::{Kernel, PrimaryBoot, platform};

struct Machine;

#[platform::export]
impl platform::Platform for Machine {
    type Boot = axplat_dyn::BootResources;
    type Memory = axplat_dyn::Memory;
    type Console = axplat_dyn::Console;
    type Timer = axplat_dyn::Timer;
    type Interrupts = axplat_dyn::InterruptController;
    type Power = axplat_dyn::Power;
    type CpuTopology = axplat_dyn::CpuTopology;
    type Initialization = axplat_dyn::Initialization;
    type Info = axplat_dyn::BoardInfo;
}

#[axplat_dyn::primary_cpu]
fn primary(boot: PrimaryBoot) -> ! {
    let kernel = Kernel::<Machine>::new(boot);
    kernel.run_with_pre_init(init_board)
}

fn init_board() {
    #[cfg(feature = "se3588-mali")]
    mali::check_reset();
    #[cfg(feature = "intel-ax210-probe")]
    let options = ax210::kernel_options(platform::boot::bootargs().unwrap_or_default());
    #[cfg(feature = "se3588-wifi")]
    let monitor = options.iter().any(|arg| arg == "ax210.mon0=1");
    #[cfg(feature = "se3588-wifi")]
    if monitor {
        starry::monitor::prepare();
    }
    #[cfg(feature = "intel-ax210-probe")]
    let _device = ax210::check_files(&options);
    #[cfg(feature = "intel-ax210-probe")]
    drop(options);
    #[cfg(feature = "se3588-powerkey")]
    power_key::start();
    #[cfg(feature = "se3588-wifi")]
    ax_runtime::init_deferred_network(_device);
    #[cfg(feature = "se3588-wifi")]
    if monitor && starry::monitor::publish().is_err() {
        log::warn!("AX210 monitor link unavailable");
    }
}

#[axplat_dyn::secondary_cpu]
fn secondary(boot: starry::SecondaryBoot) -> ! {
    Kernel::<Machine>::start_secondary(boot)
}
