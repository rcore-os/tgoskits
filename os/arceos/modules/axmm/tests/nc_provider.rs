//! Public NC allocation must not fall back to write-back memory when the
//! architecture does not support direct-map conversion.
#![cfg(not(any(target_arch = "aarch64", target_arch = "riscv64")))]

use core::num::NonZeroUsize;

use ax_alloc::{PageRequest, UsageKind};
use ax_mm::{MmError, allocate_non_cacheable, install_non_cacheable_allocation_provider};

#[test]
fn unsupported_platform_cannot_install_a_provider() {
    let request = PageRequest::contiguous(NonZeroUsize::MIN, UsageKind::Dma);
    assert_eq!(
        allocate_non_cacheable(request).unwrap_err(),
        MmError::Unsupported
    );
    assert_eq!(
        install_non_cacheable_allocation_provider(|_| Err(MmError::BadAddress)),
        Err(MmError::Unsupported)
    );
    assert_eq!(
        allocate_non_cacheable(request).unwrap_err(),
        MmError::Unsupported
    );
}
