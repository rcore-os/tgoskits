#[cfg(feature = "ax-std")]
mod runner;

#[cfg(feature = "ax-std")]
fn main() {
    runner::run();
}

#[cfg(not(feature = "ax-std"))]
fn main() {
    eprintln!(
        "arceos-test-suit requires a test feature; select a test or batch with cargo xtask arceos \
         test qemu"
    );
}

#[cfg(feature = "ax-std")]
axplat_dyn::default_platform!(Machine);

#[cfg(feature = "ax-std")]
#[axplat_dyn::primary_cpu]
fn start_primary(boot: arceos::platform::boot::PrimaryBoot) -> ! {
    arceos::Kernel::<Machine>::new(boot).run_rust_main()
}

#[cfg(feature = "ax-std")]
#[axplat_dyn::secondary_cpu]
fn start_secondary(boot: arceos::platform::boot::SecondaryBoot) -> ! {
    arceos::Kernel::<Machine>::start_secondary(boot)
}
