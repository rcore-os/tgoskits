//! Typed boot-time reservations, independent of image loading and networking.
//!
//! Static plans are executed before firmware services end. Allocations from the
//! resulting arenas use bounded live intervals. Dropping any allocation makes
//! its interval reusable; only explicitly transferred objects survive handoff.
//!
//! Pure metadata and bounded interval ownership live in the `boot-resources`
//! crate and are re-exported here; firmware-specific allocation stays in this
//! crate.

#[cfg(all(feature = "boot-resources", efi, not(target_os = "uefi")))]
pub(crate) use ::boot_resources::PLAN_MAGIC;
pub use ::boot_resources::{
    AllocationSnapshot, BootResourceArena, InitialContents, MAX_ALLOCATIONS, MAX_RESOURCES,
    PAGE_SIZE, PhysicalRange, Placement, ResourceError, ResourceId, ResourceRequest,
    ResourceSnapshot, StaticPlan,
};

/// Declares the application's boot reservations. Invoke once at module scope.
/// Inherited EFI boot requires matching pre-reserved resources; it validates
/// this plan and restores explicitly live allocations without firmware calls.
/// No application callback runs during early boot, and enabling the feature
/// without a declaration does not allocate any application memory.
#[macro_export]
macro_rules! declare_boot_resources {
    ($($request:expr),* $(,)?) => {
        const _: () = {
            #[used]
            #[unsafe(link_section = ".someboot.resources")]
            static PLAN: $crate::boot_resources::StaticPlan<{[$($request),*].len()}> =
                $crate::boot_resources::StaticPlan::new([$($request),*]);
        };
    };
}

#[cfg(feature = "boot-resources")]
mod allocation;
#[cfg(all(feature = "boot-resources", efi, not(target_os = "uefi")))]
pub(crate) use allocation::discard_static_plan;
#[cfg(all(feature = "efi-handoff", target_os = "uefi"))]
pub(crate) use allocation::firmware::boot_services_active;
#[cfg(all(
    feature = "boot-resources",
    efi,
    target_arch = "loongarch64",
    not(target_os = "uefi")
))]
pub(crate) use allocation::prepare_inherited_plan;
#[cfg(all(
    feature = "boot-resources",
    efi,
    target_arch = "loongarch64",
    not(target_os = "uefi")
))]
pub(crate) use allocation::retained_resources;
#[cfg(all(feature = "boot-resources", target_os = "uefi"))]
pub use allocation::{Allocation, reserve, reserve_image};
#[cfg(all(feature = "boot-resources", efi, not(target_os = "uefi")))]
pub(crate) use allocation::{boot_snapshots, prepare_static_plan};

/// Transfers the optional boot arena to the platform. Returns `None` when
/// this image was built without boot resource support.
///
/// # Safety
/// Call once on the boot CPU with IRQs masked, after firmware initialization
/// and before any other context can access the resource pool.
#[cfg(not(target_os = "uefi"))]
pub unsafe fn take_boot_arena() -> Option<BootResourceArena> {
    #[cfg(feature = "boot-resources")]
    {
        // SAFETY: the caller holds exclusive boot ownership through transfer.
        Some(unsafe { allocation::take_boot_arena() })
    }
    #[cfg(not(feature = "boot-resources"))]
    None
}
