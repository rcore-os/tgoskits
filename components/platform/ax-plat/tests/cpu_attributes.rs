//! Test attribute handoff without invoking hardware or owning a boot token.

extern crate self as axplat_dyn;

use ax_plat::__private::{primary_cpu, secondary_cpu};

#[macro_export]
macro_rules! __primary_cpu {
    ($entry:ident) => {
        const PRIMARY_CALLBACK: fn(u32) -> u32 = $entry;
    };
}

#[macro_export]
macro_rules! __secondary_cpu {
    ($entry:ident, $($function:tt)*) => {};
}

#[primary_cpu]
fn primary(arg: u32) -> u32 {
    arg + 1
}

#[primary_cpu]
#[cfg_attr(all(), cfg_attr(all(), cfg(any())))]
fn unavailable(_: missing::BootToken) -> ! {
    missing::start()
}

#[secondary_cpu]
fn secondary(_: missing::SecondaryBoot) -> ! {
    missing::start_secondary()
}

mod smp_platform {
    use ax_plat::__private::secondary_cpu;

    macro_rules! bind_secondary {
        ($entry:ident, $function:item) => {
            $function
            pub(super) const SECONDARY_CALLBACK: fn(u32) -> u32 = $entry;
        };
    }

    pub(crate) use bind_secondary as __secondary_cpu;

    #[secondary_cpu(crate = crate::smp_platform)]
    pub(super) fn secondary(arg: u32) -> u32 {
        arg + 2
    }
}

#[test]
fn entry_callbacks_follow_the_receiving_platform_macros() {
    assert_eq!(PRIMARY_CALLBACK(7), 8);
    assert_eq!(smp_platform::SECONDARY_CALLBACK(7), 9);
}
