#![no_std]
#![cfg_attr(feature = "verus", feature(proc_macro_hygiene))]
#![cfg_attr(all(feature = "verus", not(verus_only)), feature(stmt_expr_attributes))]

//! Typed boot-time reservations, independent of image loading and networking.
//!
//! Static plans are executed before firmware services end. Allocations from the
//! resulting arenas use bounded live intervals. Dropping any allocation makes
//! its interval reusable; only explicitly transferred objects survive handoff.

#[cfg(feature = "verus")]
use vstd::prelude::*;

#[cfg(feature = "verus")]
verus! {
pub closed spec fn resource_request_validate_contract(
    request: ResourceRequest,
    result: Result<(), ResourceError>,
) -> bool {
    let valid = crate::verification::resource_request_valid_fields(
        request.id.0,
        request.capacity,
        request.alignment,
        request.address,
        request.placement,
        request.contents,
    );
    match result {
        Ok(_) => valid,
        Err(ResourceError::InvalidRequest) => !valid,
        Err(_) => false,
    }
}
}

pub(crate) mod intervals;
pub use intervals::BootResourceArena;

#[cfg(feature = "verus")]
mod verification;

/// Size in bytes of the physical pages managed by the boot resource arena.
#[cfg_attr(feature = "verus", verus_verify)]
pub const PAGE_SIZE: u64 = 4096;
/// Maximum number of resource reservations in one boot plan or handoff record.
#[cfg_attr(feature = "verus", verus_verify)]
pub const MAX_RESOURCES: usize = 8;
/// Maximum number of simultaneously live resource allocations.
#[cfg_attr(feature = "verus", verus_verify)]
pub const MAX_ALLOCATIONS: usize = 128;
#[doc(hidden)]
#[cfg_attr(feature = "verus", verus_verify)]
pub const PLAN_MAGIC: u64 = 0x5342_5253_504c_414e;

/// Application-defined identity. Zero is reserved for an unused wire record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(transparent)]
#[cfg_attr(feature = "verus", verus_verify)]
pub struct ResourceId(
    /// Caller-defined identifier; zero marks an unused wire record.
    pub u64,
);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "verus", verus_verify)]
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
#[cfg_attr(feature = "verus", verus_verify)]
pub enum InitialContents {
    /// No immutable content is populated before firmware services end.
    Empty,
    /// The original firmware boot file; inherited stages retain the same bytes.
    FirmwareBootImage,
}

/// Pointer-free request, safe to read before relocation and allocator setup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
#[cfg_attr(feature = "verus", verus_verify)]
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
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => ensures
                #[verifier::proof_note("resource_request_validate")]
                resource_request_validate_contract(
                    self,
                    ret,
                )
        )
    )]
    pub fn validate(self) -> Result<(), ResourceError> {
        if self.id.0 == 0
            || self.capacity == 0
            || !self.capacity.is_multiple_of(PAGE_SIZE)
            || self.alignment < PAGE_SIZE
            || (self.alignment & (self.alignment - 1)) != 0
            || self.placement > 1
            || self.contents > 1
            || self.placement == 1
                && (self.address == 0
                    || !self.address.is_multiple_of(self.alignment)
                    || self.address.checked_add(self.capacity).is_none())
        {
            #[cfg(verus_only)]
            proof! {
                assert(!crate::verification::resource_request_valid_fields(
                    self.id.0,
                    self.capacity,
                    self.alignment,
                    self.address,
                    self.placement,
                    self.contents,
                ));
            }
            return Err(ResourceError::InvalidRequest);
        }
        #[cfg(verus_only)]
        proof! {
            assert(crate::verification::resource_request_valid_fields(
                self.id.0,
                self.capacity,
                self.alignment,
                self.address,
                self.placement,
                self.contents,
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
#[cfg_attr(feature = "verus", verus_verify)]
/// Half-open physical address range `[start, start + len)` in bytes.
pub struct PhysicalRange {
    /// Physical start address in bytes.
    pub start: u64,
    /// Extent of the range in bytes.
    pub len: u64,
}

#[cfg_attr(feature = "verus", verus_verify)]
impl PhysicalRange {
    /// Creates a range without checking whether it is valid.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => ensures
                #[verifier::proof_note("physical_range_new")]
                crate::verification::physical_range_new_contract(start, len, ret)
        )
    )]
    pub const fn new(start: u64, len: u64) -> Self {
        Self { start, len }
    }
    /// Returns the exclusive end address, or `None` if the range overflows.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => ensures
                #[verifier::proof_note("physical_range_end")]
                crate::verification::physical_range_end_contract(self, ret)
        )
    )]
    pub fn end(self) -> Option<u64> {
        self.start.checked_add(self.len)
    }
    /// Reports whether the range has a nonzero start, nonzero length, and a
    /// non-overflowing end address.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => ensures
                #[verifier::proof_note("physical_range_valid")]
                crate::verification::physical_range_valid_contract(self, ret)
        )
    )]
    pub fn valid(self) -> bool {
        self.start != 0 && self.len != 0 && self.start.checked_add(self.len).is_some()
    }
    /// Reports whether both valid ranges exist and `other` lies entirely
    /// within this range.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => ensures
                #[verifier::proof_note("physical_range_contains")]
                crate::verification::physical_range_contains_contract(self, other, ret)
        )
    )]
    pub fn contains(self, other: Self) -> bool {
        let self_end = match self.end() {
            Some(value) => value,
            None => return false,
        };
        let other_end = match other.end() {
            Some(value) => value,
            None => return false,
        };
        self.start != 0
            && self.len != 0
            && other.start != 0
            && other.len != 0
            && other.start >= self.start
            && other_end <= self_end
    }
    /// Reports whether both valid half-open ranges intersect.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => ensures
                #[verifier::proof_note("physical_range_overlaps")]
                crate::verification::physical_range_overlaps_contract(self, other, ret)
        )
    )]
    pub fn overlaps(self, other: Self) -> bool {
        let self_end = match self.end() {
            Some(value) => value,
            None => return false,
        };
        let other_end = match other.end() {
            Some(value) => value,
            None => return false,
        };
        self.start != 0
            && self.len != 0
            && other.start != 0
            && other.len != 0
            && self.start < other_end
            && other.start < self_end
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
#[cfg_attr(feature = "verus", verus_verify)]
/// Description of a reserved boot resource in a handoff record.
pub struct ResourceSnapshot {
    /// Nonzero resource identity matching the original request.
    pub id: u64,
    /// Page-aligned physical extent reserved for the resource.
    pub range: PhysicalRange,
    /// Immutable prefix populated before firmware services end.
    pub initialized: u64,
}

#[cfg_attr(feature = "verus", verus_verify)]
impl ResourceSnapshot {
    /// Validates the identity, page alignment, and initialized-prefix bounds.
    ///
    /// Returns [`ResourceError::InvalidSnapshot`] on failure.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => ensures
                #[verifier::proof_note("resource_snapshot_validate")]
                crate::verification::resource_snapshot_validate_contract(self, ret)
        )
    )]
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "verus", verus_verify)]
/// Errors produced while planning, allocating, or restoring boot resources.
pub enum ResourceError {
    /// The request has an invalid identity, capacity, alignment, or placement.
    InvalidRequest,
    /// A resource or allocation snapshot violates its layout constraints.
    InvalidSnapshot,
    /// Two resource requests or reservations use the same identity.
    DuplicateId,
    /// Two reservations or live allocations overlap in physical memory.
    Overlap,
    /// The bounded resource descriptor or live-allocation table is full.
    Capacity,
    /// Firmware or available physical memory cannot satisfy the request.
    Unavailable,
    /// An underlying firmware operation failed with the given EFI status code.
    Firmware(
        /// Raw EFI status code returned from firmware.
        usize,
    ),
}

#[cfg(not(verus_only))]
impl core::fmt::Display for ResourceError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidRequest => {
                f.write_str("invalid boot resource capacity, alignment, placement, or identity")
            }
            Self::InvalidSnapshot => f.write_str("invalid boot resource range or live allocation"),
            Self::DuplicateId => f.write_str("duplicate boot resource identity"),
            Self::Overlap => f.write_str("boot resource reservations overlap"),
            Self::Capacity => f.write_str("boot resource capacity exceeded"),
            Self::Unavailable => f.write_str("boot resource is unavailable"),
            Self::Firmware(status) => {
                write!(
                    f,
                    "boot resource firmware operation failed (EFI status {status:#x})"
                )
            }
        }
    }
}

#[cfg(not(verus_only))]
impl core::error::Error for ResourceError {}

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

/// A live object transferred into the next stage; addresses are physical.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
#[cfg_attr(feature = "verus", verus_verify)]
pub struct AllocationSnapshot {
    /// Identity of the resource that owns this live allocation.
    pub resource_id: u64,
    /// Page-aligned physical extent of the live allocation.
    pub range: PhysicalRange,
}

#[cfg_attr(feature = "verus", verus_verify)]
impl AllocationSnapshot {
    /// Checks that this live allocation does not alias the validated resources
    /// except for its own resource after its initialized prefix.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => ensures
                #[verifier::proof_note("allocation_snapshot_valid_for")]
                crate::verification::allocation_valid_for_contract(
                    self,
                    resources@,
                    ret,
                )
        )
    )]
    pub fn valid_for(self, resources: &[ResourceSnapshot]) -> bool {
        if self.resource_id == 0
            || !self.range.valid()
            || !self.range.start.is_multiple_of(PAGE_SIZE)
            || !self.range.len.is_multiple_of(PAGE_SIZE)
        {
            #[cfg(verus_only)]
            proof! {
                assert(!crate::verification::allocation_layout_valid(self));
                assert(!crate::verification::allocation_valid_for_slice(
                    resources@,
                    self,
                ));
            }
            return false;
        }
        #[cfg(verus_only)]
        proof! {
            assert(crate::verification::allocation_layout_valid(self));
        }
        let mut i = 0usize;
        #[cfg_attr(
            feature = "verus",
            verus_spec(
                invariant (
                    i <= resources.len()
                    && crate::verification::allocation_layout_valid(self)
                    && forall|r: int| #![auto]
                        0 <= r < i as int
                            ==> crate::verification::resource_allows_allocation(
                                resources@[r],
                                self,
                            )
                ),
                decreases resources.len() - i
            )
        )]
        while i < resources.len() {
            let resource = resources[i];
            let allowed = !resource.range.overlaps(self.range)
                || (resource.id == self.resource_id
                    && match resource.range.start.checked_add(resource.initialized) {
                        Some(end) => self.range.start >= end,
                        None => false,
                    });
            if !allowed {
                #[cfg(verus_only)]
                proof! {
                    assert(resources@[i as int] == resource);
                    assert(!crate::verification::resource_allows_allocation(
                        resource,
                        self,
                    ));
                    assert(!crate::verification::allocation_valid_for_slice(
                        resources@,
                        self,
                    ));
                }
                return false;
            }
            #[cfg(verus_only)]
            proof! {
                assert(resources@[i as int] == resource);
                assert(crate::verification::resource_allows_allocation(
                    resource,
                    self,
                ));
            }
            i += 1;
        }
        #[cfg(verus_only)]
        proof! {
            assert(crate::verification::allocation_valid_for_slice(
                resources@,
                self,
            ));
        }
        true
    }
}
