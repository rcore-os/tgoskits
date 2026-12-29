//! Platform archive linked with the selected C application by axbuild.

#![no_std]

extern crate ax_libc as _;

axplat_dyn::default_platform!(Machine);

#[axplat_dyn::primary_cpu]
fn start(boot: arceos::PrimaryBoot) -> ! {
    arceos::Kernel::<Machine>::new(boot).run(run_application)
}

#[axplat_dyn::secondary_cpu]
fn start_secondary(boot: arceos::platform::boot::SecondaryBoot) -> ! {
    arceos::Kernel::<Machine>::start_secondary(boot)
}

fn run_application() {
    unsafe extern "C" {
        safe fn main() -> core::ffi::c_int;
    }
    main();
}
