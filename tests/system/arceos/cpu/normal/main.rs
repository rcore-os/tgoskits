#![no_std]
#![no_main]
extern crate ax_std as std;

// Only the chosen call sequence is generated; test implementations are library modules.
include!(concat!(env!("OUT_DIR"), "/selected_batch.rs"));

#[unsafe(no_mangle)]
fn main() {
    run_selected_batch();
    std::process::exit(0);
}

axplat_dyn::default_platform!(Machine);

#[axplat_dyn::primary_cpu]
fn start(boot: arceos::PrimaryBoot) -> ! {
    arceos::Kernel::<Machine>::new(boot).run(main)
}

#[axplat_dyn::secondary_cpu]
fn start_secondary(boot: arceos::platform::boot::SecondaryBoot) -> ! {
    arceos::Kernel::<Machine>::start_secondary(boot)
}
