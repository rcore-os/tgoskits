//! Verus specifications and proof entries for pure boot-resource metadata.

use vstd::prelude::*;
#[cfg(verus_only)]
use vstd::{
    arithmetic::{div_mod::*, mul::*},
    std_specs::num::next_multiple_of,
};

#[cfg(verus_only)]
use crate::intervals::Slot;
#[cfg(verus_only)]
use crate::{
    AllocationSnapshot, MAX_ALLOCATIONS, MAX_RESOURCES, PAGE_SIZE, PhysicalRange, ResourceError,
    ResourceSnapshot,
};

verus! {

/// Half-open physical range with nonzero start and length and no end overflow.
pub open spec fn physical_range_end(range: PhysicalRange) -> Option<u64> {
    if (range.start as int) + (range.len as int) <= u64::MAX as int {
        Some(((range.start as int) + (range.len as int)) as u64)
    } else {
        None
    }
}

pub open spec fn physical_range_valid(range: PhysicalRange) -> bool {
    &&& range.start != 0
    &&& range.len != 0
    &&& (range.start as int) + (range.len as int) <= u64::MAX as int
}

pub open spec fn physical_range_contains(range: PhysicalRange, other: PhysicalRange) -> bool {
    &&& physical_range_valid(range)
    &&& physical_range_valid(other)
    &&& other.start as int >= range.start as int
    &&& (other.start as int) + (other.len as int)
        <= (range.start as int) + (range.len as int)
}

pub open spec fn physical_range_overlaps(a: PhysicalRange, b: PhysicalRange) -> bool {
    &&& physical_range_valid(a)
    &&& physical_range_valid(b)
    &&& (a.start as int) < (b.start as int) + (b.len as int)
    &&& (b.start as int) < (a.start as int) + (a.len as int)
}

pub open spec fn physical_range_new_contract(
    start: u64,
    len: u64,
    result: PhysicalRange,
) -> bool {
    &&& result.start == start
    &&& result.len == len
}

pub open spec fn physical_range_valid_contract(range: PhysicalRange, result: bool) -> bool {
    result == physical_range_valid(range)
}

pub open spec fn physical_range_end_contract(range: PhysicalRange, result: Option<u64>) -> bool {
    result == physical_range_end(range)
}

pub open spec fn physical_range_contains_contract(
    range: PhysicalRange,
    other: PhysicalRange,
    result: bool,
) -> bool {
    result == physical_range_contains(range, other)
}

pub open spec fn physical_range_overlaps_contract(
    a: PhysicalRange,
    b: PhysicalRange,
    result: bool,
) -> bool {
    result == physical_range_overlaps(a, b)
}

pub open spec fn page_aligned_value(value: u64) -> bool {
    (value as int) % (PAGE_SIZE as int) == 0
}

pub open spec fn resource_snapshot_valid(resource: ResourceSnapshot) -> bool {
    &&& resource.id != 0
    &&& physical_range_valid(resource.range)
    &&& page_aligned_value(resource.range.start)
    &&& page_aligned_value(resource.range.len)
    &&& resource.initialized <= resource.range.len
}

pub open spec fn resource_request_valid_fields(
    id: u64,
    capacity: u64,
    alignment: u64,
    address: u64,
    placement: u64,
    contents: u64,
) -> bool {
    &&& id != 0
    &&& capacity != 0
    &&& page_aligned_value(capacity)
    &&& alignment >= PAGE_SIZE
    &&& is_power_of_two_u64(alignment)
    &&& placement <= 1
    &&& contents <= 1
    &&& (placement == 1 ==> {
        &&& address != 0
        &&& (address as int) % (alignment as int) == 0
        &&& (address as int) + (capacity as int) <= u64::MAX as int
    })
}


pub open spec fn resource_snapshot_validate_contract(
    resource: ResourceSnapshot,
    result: Result<(), ResourceError>,
) -> bool {
    match result {
        Ok(_) => resource_snapshot_valid(resource),
        Err(ResourceError::InvalidSnapshot) => !resource_snapshot_valid(resource),
        Err(_) => false,
    }
}

pub proof fn physical_range_valid_nonzero(range: PhysicalRange)
    ensures
        physical_range_valid(range) ==> range.start != 0 && range.len != 0,
{
}

pub proof fn resource_snapshot_valid_bounds(resource: ResourceSnapshot)
    ensures
        resource_snapshot_valid(resource) ==> {
            &&& resource.id != 0
            &&& resource.initialized <= resource.range.len
            &&& physical_range_valid(resource.range)
        },
{
}

pub open spec fn same_allocation_spec(a: AllocationSnapshot, b: AllocationSnapshot) -> bool {
    &&& a.resource_id == b.resource_id
    &&& a.range.start == b.range.start
    &&& a.range.len == b.range.len
}

pub(crate) open spec fn same_slot_spec(a: Slot, b: Slot) -> bool {
    &&& same_allocation_spec(a.allocation, b.allocation)
    &&& a.generation == b.generation
}

pub open spec fn allocation_default(allocation: AllocationSnapshot) -> bool {
    &&& allocation.resource_id == 0
    &&& allocation.range.start == 0
    &&& allocation.range.len == 0
}

pub open spec fn allocation_empty(allocation: AllocationSnapshot) -> bool {
    allocation_default(allocation)
}

pub open spec fn is_power_of_two_u64(value: u64) -> bool {
    value != 0 && (value & ((value - 1) as u64)) == 0
}

pub open spec fn alignment_for(alignment: u64) -> u64 {
    if alignment > PAGE_SIZE { alignment } else { PAGE_SIZE }
}

pub open spec fn rounded_page_bytes(bytes: u64) -> Option<u64> {
    let rounded = next_multiple_of(bytes as int, PAGE_SIZE as int);
    if rounded <= u64::MAX as int {
        Some(rounded as u64)
    } else {
        None
    }
}

pub open spec fn allocation_layout_valid(allocation: AllocationSnapshot) -> bool {
    &&& allocation.resource_id != 0
    &&& physical_range_valid(allocation.range)
    &&& page_aligned_value(allocation.range.start)
    &&& page_aligned_value(allocation.range.len)
}

pub open spec fn resource_snapshot_empty(resource: ResourceSnapshot) -> bool {
    &&& resource.id == 0
    &&& resource.range.start == 0
    &&& resource.range.len == 0
    &&& resource.initialized == 0
}

pub open spec fn same_resource_spec(a: ResourceSnapshot, b: ResourceSnapshot) -> bool {
    &&& a.id == b.id
    &&& a.range.start == b.range.start
    &&& a.range.len == b.range.len
    &&& a.initialized == b.initialized
}

pub open spec fn resource_pair_disjoint(a: ResourceSnapshot, b: ResourceSnapshot) -> bool {
    &&& a.id != b.id
    &&& !physical_range_overlaps(a.range, b.range)
}

pub open spec fn allocation_pair_disjoint(
    a: AllocationSnapshot,
    b: AllocationSnapshot,
) -> bool {
    !physical_range_overlaps(a.range, b.range)
}

pub proof fn lemma_empty_resource_allows_allocation(
    resource: ResourceSnapshot,
    allocation: AllocationSnapshot,
)
    requires
        resource_snapshot_empty(resource),
    ensures
        resource_allows_allocation(resource, allocation),
{
    assert(!physical_range_valid(resource.range));
    assert(!physical_range_overlaps(resource.range, allocation.range));
}

pub open spec fn resource_allows_allocation(
    resource: ResourceSnapshot,
    allocation: AllocationSnapshot,
) -> bool {
    !physical_range_overlaps(resource.range, allocation.range)
        || (
            resource.id == allocation.resource_id
            && resource.range.start as int + resource.initialized as int
                <= u64::MAX as int
            && allocation.range.start as int
                >= resource.range.start as int + resource.initialized as int
        )
}

pub open spec fn allocation_valid_for_slice(
    resources: Seq<ResourceSnapshot>,
    allocation: AllocationSnapshot,
) -> bool {
    &&& allocation_layout_valid(allocation)
    &&& forall|r: int| #![auto]
        0 <= r < resources.len()
            ==> resource_allows_allocation(resources[r], allocation)
}

pub open spec fn allocation_valid_for_contract(
    allocation: AllocationSnapshot,
    resources: Seq<ResourceSnapshot>,
    result: bool,
) -> bool {
    result == allocation_valid_for_slice(resources, allocation)
}

pub open spec fn transferable_tail_from_resource(
    resource: ResourceSnapshot,
    range: PhysicalRange,
) -> Option<PhysicalRange> {
    let resource_end = (resource.range.start as int) + (resource.range.len as int);
    let range_end = (range.start as int) + (range.len as int);
    if resource_end < range_end {
        Some(PhysicalRange {
            start: resource_end as u64,
            len: (range_end - resource_end) as u64,
        })
    } else {
        None
    }
}

pub open spec fn transferable_tail_matches_resource(
    resource: ResourceSnapshot,
    range: PhysicalRange,
    tail: Option<PhysicalRange>,
) -> bool {
    match transferable_tail_from_resource(resource, range) {
        Some(expected) => match tail {
            Some(actual) => {
                actual.start == expected.start && actual.len == expected.len
            }
            None => false,
        },
        None => tail is None,
    }
}

pub open spec fn live_prefix_compatible(
    resource: ResourceSnapshot,
    allocation: AllocationSnapshot,
) -> bool {
    !physical_range_overlaps(resource.range, allocation.range)
        || allocation.range.start as int
            >= resource.range.start as int + resource.initialized as int
}

pub open spec fn resources_slice_valid(resources: Seq<ResourceSnapshot>) -> bool {
    forall|i: int|
        0 <= i < resources.len()
            ==> #[trigger] resource_snapshot_valid(resources[i])
}

pub open spec fn resources_slice_unique_disjoint(resources: Seq<ResourceSnapshot>) -> bool {
    forall|i: int, j: int|
        0 <= i < resources.len() && i < j < resources.len()
            ==> #[trigger] resource_pair_disjoint(resources[i], resources[j])
}

pub open spec fn restore_inputs_acceptable(
    old_generation: u64,
    resources: Seq<ResourceSnapshot>,
    live: Seq<AllocationSnapshot>,
) -> bool {
    &&& resources.len() <= MAX_RESOURCES
    &&& live.len() <= MAX_ALLOCATIONS
    &&& resources_prefix_checked(resources, resources.len() as int)
    &&& live_prefix_checked(resources, live, live.len() as int)
    &&& old_generation as int + live.len() as int <= u64::MAX as int
}

pub open spec fn resources_prefix_checked(
    resources: Seq<ResourceSnapshot>,
    n: int,
) -> bool {
    &&& 0 <= n <= resources.len()
    &&& forall|i: int| #![auto]
        0 <= i < n ==> resource_snapshot_valid(resources[i])
    &&& forall|i: int, j: int| #![auto]
        0 <= i < j < n ==> resource_pair_disjoint(resources[i], resources[j])
}

pub open spec fn live_prefix_checked(
    resources: Seq<ResourceSnapshot>,
    live: Seq<AllocationSnapshot>,
    n: int,
) -> bool {
    &&& 0 <= n <= live.len()
    &&& forall|i: int| #![trigger allocation_valid_for_slice(resources, live[i])]
        0 <= i < n ==> allocation_valid_for_slice(resources, live[i])
    &&& forall|i: int, j: int| #![trigger allocation_pair_disjoint(live[i], live[j])]
        0 <= i < j < n ==> allocation_pair_disjoint(live[i], live[j])
}

pub open spec fn restore_capacity_error(
    old_generation: u64,
    resources: Seq<ResourceSnapshot>,
    live: Seq<AllocationSnapshot>,
) -> bool {
    resources.len() > MAX_RESOURCES
        || live.len() > MAX_ALLOCATIONS
        || (resources.len() <= MAX_RESOURCES
            && live.len() <= MAX_ALLOCATIONS
            && resources_prefix_checked(resources, resources.len() as int)
            && exists|k: int| #![trigger live_prefix_checked(resources, live, k + 1)]
                0 <= k < live.len()
                    && old_generation as int + k as int == u64::MAX as int
                    && live_prefix_checked(resources, live, k + 1))
}

pub open spec fn restore_invalid_snapshot_error(
    old_generation: u64,
    resources: Seq<ResourceSnapshot>,
    live: Seq<AllocationSnapshot>,
) -> bool {
    &&& resources.len() <= MAX_RESOURCES
    &&& live.len() <= MAX_ALLOCATIONS
    &&& ((exists|i: int| #![trigger resources_prefix_checked(resources, i)]
        0 <= i < resources.len()
            && resources_prefix_checked(resources, i)
            && !resource_snapshot_valid(resources[i]))
                || (resources_prefix_checked(resources, resources.len() as int)
                    && exists|k: int| #![trigger live_prefix_checked(resources, live, k)]
                        0 <= k < live.len()
                            && old_generation as int + k as int
                                <= u64::MAX as int
                            && live_prefix_checked(resources, live, k)
                            && !allocation_valid_for_slice(
                                resources,
                                live[k],
                            )))
}

pub open spec fn restore_overlap_error(
    old_generation: u64,
    resources: Seq<ResourceSnapshot>,
    live: Seq<AllocationSnapshot>,
) -> bool {
    &&& resources.len() <= MAX_RESOURCES
    &&& live.len() <= MAX_ALLOCATIONS
    &&& ((exists|i: int| #![trigger resources_prefix_checked(resources, i)]
        0 <= i < resources.len()
            && resources_prefix_checked(resources, i)
            && resource_snapshot_valid(resources[i])
            && exists|j: int| #![trigger resource_pair_disjoint(resources[j], resources[i])]
                0 <= j < i
                    && !resource_pair_disjoint(
                        resources[j],
                        resources[i],
                    ))
        || (resources_prefix_checked(resources, resources.len() as int)
            && exists|k: int| #![trigger live_prefix_checked(resources, live, k)]
                0 <= k < live.len()
                    && old_generation as int + k as int
                        <= u64::MAX as int
                    && live_prefix_checked(resources, live, k)
                    && allocation_valid_for_slice(resources, live[k])
                    && exists|j: int| #![trigger physical_range_overlaps(live[j].range, live[k].range)]
                        0 <= j < k
                            && physical_range_overlaps(
                                live[j].range,
                                live[k].range,
                            )))
}

pub proof fn lemma_power_of_two_page_multiple(x: u64)
    requires
        crate::verification::is_power_of_two_u64(x),
        x >= PAGE_SIZE,
    ensures
        page_aligned_value(x),
{
    assert((x == 0u64 || (x & ((x - 1u64) as u64)) != 0u64) || x < 4096u64 || (x & 4095u64) == 0u64) by (bit_vector);
    vstd::bits::lemma_low_bits_mask_values();
    assert(vstd::bits::low_bits_mask(12) == 4095);
    vstd::bits::lemma_u64_low_bits_mask_is_mod(x, 12);
    vstd::arithmetic::power2::lemma2_to64();
    assert(vstd::arithmetic::power2::pow2(12) == 4096);
    assert(x & 4095 == x % 4096);
    assert(x as int % PAGE_SIZE as int == 0);
}

pub proof fn lemma_next_multiple_props(x: int, align: int)
    requires
        x >= 0,
        align > 0,
    ensures
        next_multiple_of(x, align) >= x,
        next_multiple_of(x, align) % align == 0,
        forall|y: int| y >= x && #[trigger] (y % align) == 0
            ==> y >= next_multiple_of(x, align),
{
    let nm = next_multiple_of(x, align);
    let r = x % align;
    assert(x == align * (x / align) + r) by {
        lemma_fundamental_div_mod(x, align);
    }
    if r == 0 {
        assert(nm == x);
        assert(nm % align == 0) by {
            lemma_mod_multiples_basic(x / align, align);
        }
    } else {
        assert(0 < r < align) by {
            lemma_remainder_upper(x, align);
            lemma_remainder_lower(x, align);
        }
        assert(nm == x + align - r);
        assert(nm >= x);
        assert(x + align - r == align * (x / align + 1)) by (nonlinear_arith)
            requires
                x == align * (x / align) + r,
        ;
        assert(nm == align * (x / align + 1));
        assert(nm % align == 0) by {
            lemma_mod_multiples_basic(x / align + 1, align);
        }
        assert forall|y: int| y >= x && #[trigger] (y % align) == 0 implies y >= nm by {
            if y < nm {
                assert(y <= x - r) by {
                    let qy = y / align;
                    assert(y == align * qy) by {
                        lemma_fundamental_div_mod(y, align);
                        lemma_mod_multiples_basic(qy, align);
                    }
                    assert(qy <= x / align) by {
                        if qy >= x / align + 1 {
                            lemma_mul_inequality(x / align + 1, qy, align);
                        }
                    }
                    lemma_mul_inequality(qy, x / align, align);
                    lemma_mul_is_commutative(qy, align);
                    lemma_mul_is_commutative(x / align, align);
                    assert(align * qy <= align * (x / align));
                    assert(y <= x - r) by (nonlinear_arith)
                        requires
                            y == align * qy,
                            align * qy <= align * (x / align),
                            x == align * (x / align) + r,
                    ;
                }
            }
        }
    }
}

}
