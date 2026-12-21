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
    ax_hal::mem::phys_ram_ranges().any(|(base, length)| {
        let Some(range_end) = base.checked_add(length) else {
            return false;
        };
        start.as_usize() >= base && end <= range_end
    })
}

/// Derives the leaf size from the platform page-table metadata, not an architecture
/// or board constant. The provider is installed only after the final root is live.
fn verified_platform_capability() -> Option<NonCacheableMemoryCapability> {
    use ax_hal::paging::{ArchPagingMeta, TableMeta};

    let max_leaf = ax_hal::mem::memory_regions()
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

/// The one capability this kernel has, if any.
///
/// The cell publishes the installed function together with everything the installer wrote
/// before it, so a caller that observes a provider also observes the state it depends on.
static PROVIDER: LazyInit<NonCacheableAllocationProvider> = LazyInit::new();
static CAPABILITY: LazyInit<NonCacheableMemoryCapability> = LazyInit::new();

/// Installs the one provider of non-cacheable runs.
///
/// # Errors
///
/// [`MmError::AlreadyExists`] reports that a provider already serves this kernel. That
/// provider stays installed: an allocation it produced can only be released through the
/// system that produced it.
pub fn install_non_cacheable_allocation_provider(
    provider: NonCacheableAllocationProvider,
) -> MmResult<()> {
    let Some(capability) = verified_platform_capability() else {
        return Err(MmError::Unsupported);
    };
    match PROVIDER.call_once(|| provider) {
        // Publish geometry in the same one-shot transition as the provider.
        Some(_) => {
            let _ = CAPABILITY.call_once(|| capability);
            Ok(())
        }
        // Another install already won, so this one is refused rather than replacing it.
        None => Err(MmError::AlreadyExists),
    }
}

/// Returns the capability published with the provider.
pub(crate) fn non_cacheable_capability() -> Option<NonCacheableMemoryCapability> {
    CAPABILITY.get().copied()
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
        Some(provider) => provider(request),
        None => Err(MmError::Unsupported),
    }
}
