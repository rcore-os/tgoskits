//! Typed boot-time reservations, independent of image loading and networking.
//!
//! Static plans are executed before firmware services end. Allocations from the
//! resulting arenas use bounded live intervals. Dropping any allocation makes
//! its interval reusable; only explicitly transferred objects survive handoff.

/// Size in bytes of the physical pages managed by the boot resource arena.
pub const PAGE_SIZE: u64 = 4096;
/// Maximum number of resource reservations in one boot plan or handoff record.
pub const MAX_RESOURCES: usize = 8;
/// Maximum number of simultaneously live resource allocations.
pub const MAX_ALLOCATIONS: usize = 128;
const PLAN_MAGIC: u64 = 0x5342_5253_504c_414e;

/// Application-defined identity. Zero is reserved for an unused wire record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub struct ResourceId(
    /// Caller-defined identifier; zero marks an unused wire record.
    pub u64,
);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Placement constraint for a boot resource reservation.
pub enum Placement {
    /// Allocate the resource at any suitably aligned physical address.
    Anywhere,
    /// Allocate the resource at the specified physical start address.
    At(
        /// Required page-aligned physical start address in bytes.
        u64,
    ),
}

/// Optional immutable content populated while firmware services are active.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitialContents {
    /// No immutable content is populated before firmware services end.
    Empty,
    /// The original firmware boot file; inherited stages retain the same bytes.
    FirmwareBootImage,
}

/// Pointer-free request, safe to read before relocation and allocator setup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct ResourceRequest {
    /// Application-defined identity; zero is reserved for an unused record.
    pub id: ResourceId,
    /// Required capacity in bytes; must be a nonzero multiple of [`PAGE_SIZE`].
    pub capacity: u64,
    /// Required start alignment in bytes; must be a power of two at least
    /// [`PAGE_SIZE`].
    pub alignment: u64,
    address: u64,
    placement: u64,
    contents: u64,
}

impl ResourceRequest {
    /// Creates a request with no initial contents.
    ///
    /// The request is not validated until [`ResourceRequest::validate`] is
    /// called.
    pub const fn new(id: ResourceId, capacity: u64, alignment: u64, placement: Placement) -> Self {
        Self {
            id,
            capacity,
            alignment,
            address: match placement {
                Placement::Anywhere => 0,
                Placement::At(addr) => addr,
            },
            placement: match placement {
                Placement::Anywhere => 0,
                Placement::At(_) => 1,
            },
            contents: 0,
        }
    }

    /// Returns the requested physical placement.
    pub const fn placement(self) -> Placement {
        if self.placement == 0 {
            Placement::Anywhere
        } else {
            Placement::At(self.address)
        }
    }

    /// Sets the immutable content to populate before firmware services end.
    pub const fn with_initial_contents(mut self, contents: InitialContents) -> Self {
        self.contents = match contents {
            InitialContents::Empty => 0,
            InitialContents::FirmwareBootImage => 1,
        };
        self
    }

    /// Returns the configured initial-content mode.
    pub const fn initial_contents(self) -> InitialContents {
        if self.contents == 0 {
            InitialContents::Empty
        } else {
            InitialContents::FirmwareBootImage
        }
    }

    /// Validates the capacity, alignment, placement, identity, and contents.
    ///
    /// Returns [`ResourceError::InvalidRequest`] when any invariant is
    /// violated.
    pub fn validate(self) -> Result<(), ResourceError> {
        if self.id.0 == 0
            || self.capacity == 0
            || !self.capacity.is_multiple_of(PAGE_SIZE)
            || self.alignment < PAGE_SIZE
            || !self.alignment.is_power_of_two()
            || self.placement > 1
            || self.contents > 1
            || self.placement == 1
                && (self.address == 0
                    || !self.address.is_multiple_of(self.alignment)
                    || self.address.checked_add(self.capacity).is_none())
        {
            return Err(ResourceError::InvalidRequest);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
/// Half-open physical address range `[start, start + len)` in bytes.
pub struct PhysicalRange {
    /// Physical start address in bytes.
    pub start: u64,
    /// Extent of the range in bytes.
    pub len: u64,
}

impl PhysicalRange {
    /// Creates a range without checking whether it is valid.
    pub const fn new(start: u64, len: u64) -> Self {
        Self { start, len }
    }
    /// Returns the exclusive end address, or `None` if the range overflows.
    pub fn end(self) -> Option<u64> {
        self.start.checked_add(self.len)
    }
    /// Reports whether the range has a nonzero start, nonzero length, and a
    /// non-overflowing end address.
    pub fn valid(self) -> bool {
        self.start != 0 && self.len != 0 && self.end().is_some()
    }
    /// Reports whether both valid ranges exist and `other` lies entirely
    /// within this range.
    pub fn contains(self, other: Self) -> bool {
        self.valid() && other.valid() && other.start >= self.start && other.end() <= self.end()
    }
    /// Reports whether both valid half-open ranges intersect.
    pub fn overlaps(self, other: Self) -> bool {
        self.valid()
            && other.valid()
            && self.start < other.end().unwrap()
            && other.start < self.end().unwrap()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
/// Description of a reserved boot resource in a handoff record.
pub struct ResourceSnapshot {
    /// Nonzero resource identity matching the original request.
    pub id: u64,
    /// Page-aligned physical extent reserved for the resource.
    pub range: PhysicalRange,
    /// Immutable prefix populated before firmware services end.
    pub initialized: u64,
}

impl ResourceSnapshot {
    /// Validates the identity, page alignment, and initialized-prefix bounds.
    ///
    /// Returns [`ResourceError::InvalidSnapshot`] on failure.
    pub fn validate(self) -> Result<(), ResourceError> {
        if self.id == 0
            || !self.range.valid()
            || !self.range.start.is_multiple_of(PAGE_SIZE)
            || !self.range.len.is_multiple_of(PAGE_SIZE)
            || self.initialized > self.range.len
        {
            return Err(ResourceError::InvalidSnapshot);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
/// Errors produced while planning, allocating, or restoring boot resources.
pub enum ResourceError {
    /// The request has an invalid identity, capacity, alignment, or placement.
    #[error("invalid boot resource capacity, alignment, placement, or identity")]
    InvalidRequest,
    /// A resource or allocation snapshot violates its layout constraints.
    #[error("invalid boot resource range or live allocation")]
    InvalidSnapshot,
    /// Two resource requests or reservations use the same identity.
    #[error("duplicate boot resource identity")]
    DuplicateId,
    /// Two reservations or live allocations overlap in physical memory.
    #[error("boot resource reservations overlap")]
    Overlap,
    /// The bounded resource descriptor or live-allocation table is full.
    #[error("boot resource capacity exceeded")]
    Capacity,
    /// Firmware or available physical memory cannot satisfy the request.
    #[error("boot resource is unavailable")]
    Unavailable,
    /// An underlying firmware operation failed with the given EFI status code.
    #[error("boot resource firmware operation failed (EFI status {0:#x})")]
    Firmware(
        /// Raw EFI status code returned by firmware.
        usize,
    ),
}

/// The macro emits one of these records into a retained linker section.
#[doc(hidden)]
#[repr(C)]
pub struct StaticPlan<const N: usize> {
    magic: u64,
    count: u64,
    requests: [ResourceRequest; N],
}
impl<const N: usize> StaticPlan<N> {
    pub const fn new(requests: [ResourceRequest; N]) -> Self {
        Self {
            magic: PLAN_MAGIC,
            count: N as u64,
            requests,
        }
    }
}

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
#[cfg(not(target_os = "uefi"))]
mod intervals;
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
#[cfg(not(target_os = "uefi"))]
pub use intervals::BootResourceArena;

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

/// A live object transferred into the next stage; addresses are physical.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct AllocationSnapshot {
    /// Identity of the resource that owns this live allocation.
    pub resource_id: u64,
    /// Page-aligned physical extent of the live allocation.
    pub range: PhysicalRange,
}

impl AllocationSnapshot {
    /// The resources have already been validated. A detached allocation may
    /// outlive its arena but must not alias another arena or immutable prefix.
    pub(crate) fn valid_for(self, resources: &[ResourceSnapshot]) -> bool {
        self.resource_id != 0
            && self.range.valid()
            && self.range.start.is_multiple_of(PAGE_SIZE)
            && self.range.len.is_multiple_of(PAGE_SIZE)
            && resources.iter().all(|resource| {
                !resource.range.overlaps(self.range)
                    || (resource.id == self.resource_id
                        && self.range.start >= resource.range.start + resource.initialized)
            })
    }
}
