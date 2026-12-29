//! The one kernel-side source of non-cacheable page runs.
//!
//! [`NonCacheableAllocation::allocate`] replaces whole direct-map leaves, and its safety
//! contract is a statement about every agent that can still reach the chosen run: every
//! CPU, every other page-table root, every device transaction in flight and every alias
//! a kernel structure records. Only the system that owns those agents can make that
//! statement, so this module owns no allocator and no placement policy of its own. It
//! owns one capability, installed once, and forwards every request to it.
//!
//! Three properties keep that boundary honest:
//!
//! - the capability produces the real [`NonCacheableAllocation`], so a caller of
//!   [`allocate_non_cacheable`] receives an owner whose run and release path it cannot
//!   fabricate from pages it already holds;
//! - it is reached through one function pointer instead of platform detection, a boot
//!   flag, a device descriptor or a "current device", so no caller decides for itself
//!   that the attributes it gets are real;
//! - before a capability is installed every request is refused with
//!   [`MmError::Unsupported`], and nothing falls back to write-back pages, a fixed pool
//!   or a second memory backend.
//!
//! The slot is one-shot. The first install wins, and a later one is refused instead of
//! replacing the capability that may already serve published allocations, because those
//! allocations can only be released by the system that produced them.

use core::num::NonZeroUsize;

use ax_alloc::PageRequest;
use ax_lazyinit::LazyInit;
use ax_memory_addr::PhysAddr;

use crate::{MmError, MmResult, NonCacheableAllocation};

/// Conversion geometry proven by the platform after its final direct map is live.
///
/// The predicate is intentionally a capability field rather than an architecture or
/// board name. It is evaluated again for the candidate returned by the allocator.
#[derive(Clone, Copy)]
pub struct NonCacheableMemoryCapability {
    /// Smallest page that the conversion transaction can replace.
    pub base_page: NonZeroUsize,
    /// Largest direct-map leaf that may be replaced as one owner.
    pub max_leaf: NonZeroUsize,
    /// Whether the complete owner range is in the platform's permitted RAM ranges.
    pub allowed_range: fn(PhysAddr, usize) -> bool,
}

impl NonCacheableMemoryCapability {
    /// Returns whether a complete owner range is permitted by this capability.
    pub fn allows(&self, start: PhysAddr, size: usize) -> bool {
        (self.allowed_range)(start, size)
    }
}

/// Platform RAM predicate used at the existing post-boot provider install boundary.
fn platform_allows(start: PhysAddr, size: usize) -> bool {
    let Some(end) = start.as_usize().checked_add(size) else {
        return false;
    };
    ax_plat::mem::phys_ram_ranges().any(|(base, length)| {
        let Some(range_end) = base.checked_add(length) else {
            return false;
        };
        start.as_usize() >= base && end <= range_end
    })
}

/// Derives the leaf size from the platform page-table metadata, not an architecture
/// or board constant. The provider is installed only after the final root is live.
fn verified_platform_capability() -> Option<NonCacheableMemoryCapability> {
    use crate::paging::{ArchPagingMeta, TableMeta};

    let max_leaf = ax_plat::mem::memory_regions()
        .filter_map(|region| crate::boot_direct_map_max_leaf_size(region.flags))
        .min()?;
    Some(NonCacheableMemoryCapability {
        base_page: NonZeroUsize::new(ArchPagingMeta::PAGE_SIZE)?,
        max_leaf: NonZeroUsize::new(max_leaf)?,
        allowed_range: platform_allows,
    })
}

/// Produces one real non-cacheable run for `request`.
///
/// The provider is the single place where a kernel states the whole-run exclusivity
/// [`NonCacheableAllocation::allocate`] needs, and it is the only place that knows which
/// CPUs, roots, devices and aliases a run of this system has to account for. It therefore
/// decides which requests it can answer at all.
///
/// A provider must refuse (`Err`) every request it cannot cover: a run outside its proven
/// range, leaves another root can still reach, a device transaction it cannot stop, or an
/// alias no kernel structure records. It must answer with that call's own owner and must
/// never widen, shrink or relocate a request to make it fit, because the device address
/// and the extent the caller asked for are the ones the DMA backend publishes.
pub type NonCacheableAllocationProvider = fn(PageRequest) -> MmResult<NonCacheableAllocation>;

struct InstalledNonCacheableProvider {
    allocate: NonCacheableAllocationProvider,
    capability: NonCacheableMemoryCapability,
}

/// The allocator and its geometry become visible in the same one-shot publication.
static PROVIDER: LazyInit<InstalledNonCacheableProvider> = LazyInit::new();

/// Installs the one provider of non-cacheable runs.
///
/// # Errors
///
/// [`MmError::Unsupported`] reports that the platform has no conversion capability.
/// [`MmError::AlreadyExists`] reports that a provider already serves this kernel. That
/// provider stays installed: an allocation it produced can only be released through the
/// system that produced it.
pub fn install_non_cacheable_allocation_provider(
    provider: NonCacheableAllocationProvider,
) -> MmResult<()> {
    publish(&PROVIDER, provider, verified_platform_capability())
}

fn publish(
    slot: &LazyInit<InstalledNonCacheableProvider>,
    allocate: NonCacheableAllocationProvider,
    capability: Option<NonCacheableMemoryCapability>,
) -> MmResult {
    let capability = capability.ok_or(MmError::Unsupported)?;
    slot.call_once(|| InstalledNonCacheableProvider {
        allocate,
        capability,
    })
    .ok_or(MmError::AlreadyExists)?;
    Ok(())
}

/// Returns the capability published with the provider.
pub(crate) fn non_cacheable_capability() -> Option<NonCacheableMemoryCapability> {
    PROVIDER.get().map(|provider| provider.capability)
}

/// Allocates one non-cacheable run through the installed provider.
///
/// This is the safe entry every consumer shares: the platform DMA bridge and any
/// [`crate::SharedBuffer`] whose storage has to be genuinely non-cacheable ask here
/// instead of performing the conversion themselves, so one kernel has one place that
/// decides whether these attributes can be produced at all.
///
/// # Errors
///
/// [`MmError::Unsupported`] reports that no provider is installed, which is the honest
/// answer for a kernel that has not proven it can convert these leaves. Every other error
/// is the installed provider refusing this request, and is returned unchanged.
pub fn allocate_non_cacheable(request: PageRequest) -> MmResult<NonCacheableAllocation> {
    match PROVIDER.get() {
        Some(provider) => (provider.allocate)(request),
        None => Err(MmError::Unsupported),
    }
}

#[cfg(test)]
mod tests {
    use ax_alloc::UsageKind;

    use super::*;

    #[test]
    fn installation_publishes_one_provider_with_its_own_geometry() {
        let slot = LazyInit::new();
        let first: NonCacheableAllocationProvider = |_| Err(MmError::BadAddress);
        let second: NonCacheableAllocationProvider = |_| Err(MmError::NoMemory);
        let capability = NonCacheableMemoryCapability {
            base_page: NonZeroUsize::new(4096).unwrap(),
            max_leaf: NonZeroUsize::new(8192).unwrap(),
            allowed_range: |_, _| true,
        };
        assert_eq!(publish(&slot, first, None), Err(MmError::Unsupported));
        assert!(
            slot.get().is_none(),
            "verification failure must not consume the slot"
        );

        assert_eq!(publish(&slot, first, Some(capability)), Ok(()));
        assert_eq!(
            publish(
                &slot,
                second,
                Some(NonCacheableMemoryCapability {
                    max_leaf: capability.base_page,
                    allowed_range: |_, _| false,
                    ..capability
                })
            ),
            Err(MmError::AlreadyExists)
        );

        let installed = slot.get().expect("the winner published both fields");
        let request = PageRequest::contiguous(NonZeroUsize::MIN, UsageKind::Dma);
        assert_eq!(
            (installed.allocate)(request).unwrap_err(),
            MmError::BadAddress
        );
        assert_eq!(installed.capability.max_leaf, capability.max_leaf);
        assert!(installed.capability.allows(PhysAddr::from_usize(0), 8192));
    }
}
