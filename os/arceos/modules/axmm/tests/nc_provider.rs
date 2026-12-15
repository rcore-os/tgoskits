//! One kernel has one provider of non-cacheable runs, and this binary exercises that
//! slot once.
//!
//! The slot is process-wide and one-shot, so the whole rule is stated in one test:
//! before an install every request is refused as unsupported, an installed provider
//! answers with the result it chose, and a second install is refused instead of
//! replacing the provider that may already serve published allocations. The providers
//! here refuse instead of allocating, because this module owns the dispatch and not the
//! attribute switch: the proof behind a real run belongs to whoever implements the
//! provider, and fabricating pages here would prove nothing about it.

use core::num::NonZeroUsize;

use ax_alloc::{PageLayout, PageRequest, Placement, UsageKind};
use ax_mm::{
    MmError, MmResult, NonCacheableAllocation, allocate_non_cacheable,
    install_non_cacheable_allocation_provider,
};

fn request() -> PageRequest {
    PageRequest {
        count: NonZeroUsize::new(1).unwrap(),
        placement: Placement::Anywhere,
        physical_alignment: 0x1000,
        physical_alignment_offset: 0,
        virtual_alignment: 0x1000,
        physical_boundary: None,
        layout: PageLayout::Contiguous,
        usage: UsageKind::Dma,
        reclaim: ax_alloc::ReclaimPolicy::OnFailure,
    }
}

/// Answers every request with its own distinct refusal, so the test can tell which
/// provider the dispatch reached.
fn refusing(_: PageRequest) -> MmResult<NonCacheableAllocation> {
    Err(MmError::BadAddress)
}

/// The second provider a kernel must not be able to slip in.
fn competing(_: PageRequest) -> MmResult<NonCacheableAllocation> {
    Err(MmError::NoMemory)
}

#[test]
fn the_slot_refuses_until_installed_and_never_replaces_its_provider() {
    let request = request();
    // No provider: the request is refused, not served with other attributes.
    assert_eq!(
        allocate_non_cacheable(request).unwrap_err(),
        MmError::Unsupported
    );
    assert_eq!(install_non_cacheable_allocation_provider(refusing), Ok(()));
    // The installed provider answers, and its refusal is what the caller observes.
    assert_eq!(
        allocate_non_cacheable(request).unwrap_err(),
        MmError::BadAddress
    );
    // A later install is refused and the first provider stays in place.
    assert_eq!(
        install_non_cacheable_allocation_provider(competing),
        Err(MmError::AlreadyExists)
    );
    assert_eq!(
        allocate_non_cacheable(request).unwrap_err(),
        MmError::BadAddress
    );
}
