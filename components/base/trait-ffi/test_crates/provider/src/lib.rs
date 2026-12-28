//! Provider with renamed dependencies and no direct macro dependency.
#![no_std]

struct Provider;

use renamed_interface::platform::Clock as PrimaryClock;

impl PrimaryClock for Provider {
    fn ticks() -> u64 {
        123
    }
}

trait Assembly {
    type Clock: PrimaryClock;
}

struct Machine;

impl Assembly for Machine {
    type Clock = Provider;
}

PrimaryClock!(@bind <Machine as Assembly>::Clock);

renamed_interface::other::clock::impl_trait! {
    impl Clock for Provider { fn ticks() -> u64 { 456 } }
}

use renamed_interface::WeakClock as ClockAlias;

#[renamed_interface::impl_extern_trait]
impl ClockAlias for Provider {
    fn base() -> u64 {
        90
    }
}
