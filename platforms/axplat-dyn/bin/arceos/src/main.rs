//! The platform owns the executable and chooses one application at link time.

mod application;

use arceos::{Kernel, PrimaryBoot, platform};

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
    kernel.run_rust_main()
}

fn main() {
    application::run();
}

#[axplat_dyn::secondary_cpu]
fn secondary(boot: arceos::SecondaryBoot) -> ! {
    Kernel::<Machine>::start_secondary(boot)
}
