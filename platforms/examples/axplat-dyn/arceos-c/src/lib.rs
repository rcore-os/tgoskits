//! Platform archive linked with the selected C application by axbuild.

#![no_std]

extern crate ax_libc as _;

axplat_dyn::entry!(start, arceos::start_secondary);

fn start(boot: arceos::PrimaryBoot) -> ! {
    unsafe extern "C" {
        safe fn main();
    }
    arceos::start(boot, || main())
}
