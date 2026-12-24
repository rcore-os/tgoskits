//! Test-only initialization helper for the host kernel address space fixture.

use std::sync::Once;

use super::*;

static INIT: Once = Once::new();

/// Initializes `KERNEL_ASPACE` once with a host metadata-only address space.
pub(crate) fn ensure_kernel_aspace_for_test() {
    INIT.call_once(|| {
        let aspace = AddrSpace::new_empty_kernel_virtual_for_test(
            VirtAddr::from(0xffff_8000_0000_0000),
            0x1000_0000,
        );
        KERNEL_ASPACE.init_once(RawSpinLock::new(aspace));
    });
}
