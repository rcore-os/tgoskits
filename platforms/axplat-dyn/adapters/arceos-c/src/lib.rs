//! Platform archive linked with the selected C application by axbuild.

#![no_std]

extern crate ax_libc as _;

axplat_dyn::entry!(start, arceos::start_secondary);

fn start(boot: arceos::PrimaryBoot) -> ! {
    arceos::start(boot, run_application)
}

fn run_application() {
    unsafe extern "C" {
        safe fn main() -> core::ffi::c_int;
    }
    main();
}
