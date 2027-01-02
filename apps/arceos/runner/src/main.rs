//! Boot the dynamic platform and run the selected ArceOS application.

mod application;

use arceos::{Kernel, PrimaryBoot};

axplat_dyn::default_platform!(Machine);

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
