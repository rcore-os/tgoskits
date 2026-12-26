use core::panic::Location;

use ax_sync::lock_api::{MutexClass, SleepingMutexAdapter};
use lock_api::RawMutex;

enum NonSleepingClass {}

impl MutexClass for NonSleepingClass {
    const SITE: &'static Location<'static> = Location::caller();
}

fn require_raw_mutex<R: RawMutex>() {}

fn main() {
    // The adapter must not satisfy RawMutex without an explicit
    // SleepingMutexClass implementation from a runtime with that guarantee.
    require_raw_mutex::<SleepingMutexAdapter<NonSleepingClass>>();
}
