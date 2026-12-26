//! Bounded ownership of arena intervals, independent of firmware and locks.
#[cfg(feature = "verus")]
use vstd::prelude::*;

use super::{
    AllocationSnapshot, MAX_ALLOCATIONS, MAX_RESOURCES, PhysicalRange, ResourceError, ResourceId,
    ResourceSnapshot,
};
#[derive(Clone, Copy)]
#[cfg_attr(feature = "verus", verus_verify)]
pub(crate) struct Slot {
    pub(crate) allocation: AllocationSnapshot,
    pub(crate) generation: u64,
}

/// Bounded arena metadata prepared by the boot CPU and moved to the platform.
#[cfg_attr(feature = "verus", verus_verify)]
pub struct BootResourceArena {
    pub(crate) resources: [ResourceSnapshot; MAX_RESOURCES],
    pub(crate) slots: [Slot; MAX_ALLOCATIONS],
    pub(crate) generation: u64,
}
#[cfg_attr(feature = "verus", verus_verify)]
impl BootResourceArena {
    #[doc(hidden)]
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => ensures
                #[verifier::proof_note("boot_resource_new")]
                new_contract(&ret)
        )
    )]
    pub const fn new() -> Self {
        Self {
            resources: [ResourceSnapshot {
                id: 0,
                range: PhysicalRange::new(0, 0),
                initialized: 0,
            }; MAX_RESOURCES],
            slots: [Slot {
                allocation: AllocationSnapshot {
                    resource_id: 0,
                    range: PhysicalRange::new(0, 0),
                },
                generation: 0,
            }; MAX_ALLOCATIONS],
            generation: 0,
        }
    }

    /// Restores resource and live-allocation snapshots for host tests.
    #[cfg(feature = "test-fixtures")]
    pub fn from_snapshots(
        resources: &[ResourceSnapshot],
        live: &[AllocationSnapshot],
    ) -> Result<Self, ResourceError> {
        let mut arena = Self::new();
        match arena.restore(resources, live) {
            Ok(()) => Ok(arena),
            Err(error) => Err(error),
        }
    }

    #[doc(hidden)]
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                true,
            ensures
                #[verifier::proof_note("boot_resource_restore")]
                restore_contract(
                    old(self),
                    final(self),
                    resources@,
                    live@,
                    ret,
                )
        )
    )]
    pub fn restore(
        &mut self,
        resources: &[ResourceSnapshot],
        live: &[AllocationSnapshot],
    ) -> Result<(), ResourceError> {
        if resources.len() > MAX_RESOURCES || live.len() > MAX_ALLOCATIONS {
            #[cfg(verus_only)]
            proof! {
                assert(crate::verification::restore_capacity_error(
                    self.generation,
                    resources@,
                    live@,
                ));
                assert(same_arena_state(old(self), self));
            }
            return Err(ResourceError::Capacity);
        }
        let template = Self::new();
        let mut next_resources = template.resources;
        let mut next_slots = template.slots;
        // Never reuse a generation even across restoration of the same arena.
        let mut arena_generation = self.generation;
        #[cfg(verus_only)]
        proof! {
            assert(resources_empty_tail_prefix(next_resources));
            assert(slots_allowed_by_resources(
                next_resources,
                next_slots,
            ));
            assert(arena_parts_invariant(
                next_resources,
                next_slots,
                arena_generation,
            ));
        }
        let mut i = 0usize;
        #[cfg_attr(
            feature = "verus",
            verus_spec(
                invariant (
                    restore_resource_prefix(
                        next_resources,
                        next_slots,
                        arena_generation,
                        resources@,
                        live@,
                        self.generation,
                        i,
                    )
                ),
                decreases resources.len() - i
            )
        )]
        while i < resources.len() {
            let resource = resources[i];
            #[cfg(verus_only)]
            proof! {
                assert(resources@[i as int] == resource);
            }
            let validation = resource.validate();
            match validation {
                Ok(()) => {}
                Err(_) => {
                    #[cfg(verus_only)]
                    proof! {
                        assert forall|k: int| #![auto]
                            0 <= k < i as int implies crate::verification::resource_snapshot_valid(
                                resources@[k],
                            )
                        by {
                        }
                        assert forall|k: int, l: int| #![auto]
                            0 <= k < l < i as int implies crate::verification::resource_pair_disjoint(
                                resources@[k],
                                resources@[l],
                            )
                        by {
                        }
                        assert(crate::verification::resources_prefix_checked(
                            resources@,
                            i as int,
                        ));
                        assert(!crate::verification::resource_snapshot_valid(resource));
                        assert(crate::verification::restore_invalid_snapshot_error(
                            self.generation,
                            resources@,
                            live@,
                        ));
                        assert(same_arena_state(old(self), self));
                    }
                    return Err(ResourceError::InvalidSnapshot);
                }
            }
            #[cfg(verus_only)]
            proof! {
                assert(crate::verification::resource_snapshot_valid(resource));
            }
            let mut j = 0usize;
            #[cfg_attr(
                feature = "verus",
                verus_spec(
                    invariant (
                        j <= i
                        && i < resources.len()
                        && restore_resource_prefix(
                            next_resources,
                            next_slots,
                            arena_generation,
                            resources@,
                            live@,
                            self.generation,
                            i,
                        )
                        && crate::verification::resource_snapshot_valid(
                            resource,
                        )
                        && resources@[i as int] == resource
                        && forall|k: int| #![auto]
                            0 <= k < j
                                ==> crate::verification::resource_pair_disjoint(
                                    resources[k],
                                    resource,
                                )
                    ),
                    decreases i - j
                )
            )]
            while j < i {
                let previous = resources[j];
                #[cfg(verus_only)]
                proof! {
                    assert(resources@[j as int] == previous);
                }
                if previous.id == resource.id || previous.range.overlaps(resource.range) {
                    #[cfg(verus_only)]
                    proof! {
                        assert forall|k: int| #![auto]
                            0 <= k < i as int implies crate::verification::resource_snapshot_valid(
                                resources@[k],
                            )
                        by {
                        }
                        assert forall|k: int, l: int| #![auto]
                            0 <= k < l < i as int implies crate::verification::resource_pair_disjoint(
                                resources@[k],
                                resources@[l],
                            )
                        by {
                        }
                        assert(crate::verification::resources_prefix_checked(
                            resources@,
                            i as int,
                        ));
                        assert(crate::verification::resource_snapshot_valid(resource));
                        assert(!crate::verification::resource_pair_disjoint(
                            resources@[j as int],
                            resources@[i as int],
                        ));
                        assert(crate::verification::restore_overlap_error(
                            self.generation,
                            resources@,
                            live@,
                        ));
                        assert(same_arena_state(old(self), self));
                    }
                    return Err(ResourceError::Overlap);
                }
                #[cfg(verus_only)]
                proof! {
                    assert(crate::verification::resource_pair_disjoint(
                        previous,
                        resource,
                    ));
                }
                j += 1;
            }
            next_resources[i] = resource;
            #[cfg(verus_only)]
            proof! {
                assert forall|k: int, l: int| #![auto]
                    0 <= k < l < i + 1
                        implies crate::verification::resource_pair_disjoint(
                            resources[k],
                            resources[l],
                        ) by {
                    if l == i {
                        assert(crate::verification::resource_pair_disjoint(
                            resources[k],
                            resource,
                        ));
                    }
                }
                assert forall|k: int| #![auto]
                    0 <= k < i + 1 implies crate::verification::resource_snapshot_valid(
                        resources[k],
                    ) by {
                    if k == i {
                        assert(crate::verification::resource_snapshot_valid(
                            resource,
                        ));
                    }
                }
                assert(crate::verification::same_resource_spec(
                    next_resources[i as int],
                    resources[i as int],
                ));
                assert forall|k: int| #![auto]
                    0 <= k < i + 1 implies (
                        crate::verification::same_resource_spec(
                            next_resources[k],
                            resources[k],
                        ) && crate::verification::resource_snapshot_valid(
                            resources[k],
                        )
                    )
                by {
                    if k == i {
                        assert(crate::verification::same_resource_spec(
                            next_resources[i as int],
                            resources[i as int],
                        ));
                    }
                }
                assert forall|k: int| #![auto]
                    i + 1 <= k < MAX_RESOURCES implies {
                        crate::verification::resource_snapshot_empty(
                            next_resources[k],
                        )
                    }
                by {
                }
                assert forall|k: int| #![auto]
                    0 <= k < MAX_ALLOCATIONS implies {
                        &&& crate::verification::allocation_empty(
                            next_slots[k].allocation,
                        )
                        &&& next_slots[k].generation == 0
                    }
                by {
                }
                assert forall|k: int| #![auto]
                    0 <= k < MAX_ALLOCATIONS implies (
                        crate::verification::allocation_empty(
                            next_slots[k].allocation,
                        ) || crate::verification::allocation_layout_valid(
                            next_slots[k].allocation,
                        )
                    )
                by {
                }
                assert forall|k: int, l: int| #![auto]
                    0 <= k < MAX_ALLOCATIONS
                        && 0 <= l < MAX_ALLOCATIONS
                        && k != l
                        && crate::verification::allocation_layout_valid(
                            next_slots[k].allocation,
                        )
                        && crate::verification::allocation_layout_valid(
                            next_slots[l].allocation,
                        )
                        implies !crate::verification::physical_range_overlaps(
                            next_slots[k].allocation.range,
                            next_slots[l].allocation.range,
                        )
                by {
                    assert(crate::verification::allocation_empty(
                        next_slots[k as int].allocation,
                    ));
                    assert(!crate::verification::allocation_layout_valid(
                        next_slots[k as int].allocation,
                    ));
                }
                assert forall|k: int| #![auto]
                    0 <= k < MAX_ALLOCATIONS
                        implies next_slots[k].generation <= arena_generation
                by {
                    assert(next_slots[k as int].generation == 0);
                }
                assert forall|k: int| #![auto]
                    0 <= k < MAX_RESOURCES implies (
                        crate::verification::resource_snapshot_empty(
                            next_resources[k],
                        ) || crate::verification::resource_snapshot_valid(
                            next_resources[k],
                        )
                    )
                by {
                    if k < i as int {
                        assert(crate::verification::same_resource_spec(
                            next_resources[k],
                            resources[k],
                        ));
                    } else if k == i as int {
                        assert(crate::verification::resource_snapshot_valid(
                            next_resources[k as int],
                        ));
                    }
                }
                assert forall|k: int, l: int| #![auto]
                    0 <= k < MAX_RESOURCES
                        && 0 <= l < MAX_RESOURCES
                        && k != l
                        && crate::verification::resource_snapshot_valid(
                            next_resources[k],
                        )
                        && crate::verification::resource_snapshot_valid(
                            next_resources[l],
                        )
                        implies {
                            &&& next_resources[k].id != next_resources[l].id
                            &&& !crate::verification::physical_range_overlaps(
                                next_resources[k].range,
                                next_resources[l].range,
                            )
                        }
                by {
                    if k < l {
                        assert(crate::verification::same_resource_spec(
                            next_resources[k],
                            resources[k],
                        ));
                        assert(crate::verification::same_resource_spec(
                            next_resources[l],
                            resources[l],
                        ));
                        assert(crate::verification::resource_pair_disjoint(
                            resources[k],
                            resources[l],
                        ));
                        assert(crate::verification::resource_pair_disjoint(
                            next_resources[k as int],
                            next_resources[l as int],
                        ));
                    } else {
                        assert(crate::verification::same_resource_spec(
                            next_resources[l],
                            resources[l],
                        ));
                        assert(crate::verification::same_resource_spec(
                            next_resources[k],
                            resources[k],
                        ));
                        assert(crate::verification::resource_pair_disjoint(
                            resources[l],
                            resources[k],
                        ));
                        assert(crate::verification::resource_pair_disjoint(
                            next_resources[l as int],
                            next_resources[k as int],
                        ));
                    }
                }
                assert(restore_resource_prefix(
                    next_resources,
                    next_slots,
                    arena_generation,
                    resources@,
                    live@,
                    self.generation,
                    (i + 1) as usize,
                ));
            }
            i += 1;
        }
        #[cfg(verus_only)]
        proof! {
            assert(resources.len() <= i);
            assert(i <= resources.len());
            assert(i == resources.len());
            assert(resources.len() as int == i as int);
            assert(restore_resource_prefix(
                next_resources,
                next_slots,
                arena_generation,
                resources@,
                live@,
                self.generation,
                i,
            ));
            assert forall|r: int| #![auto]
                0 <= r < resources.len() implies (
                    crate::verification::same_resource_spec(
                        next_resources[r],
                        resources[r],
                    ) && crate::verification::resource_snapshot_valid(
                        resources[r],
                    ) && crate::verification::resource_snapshot_valid(
                        next_resources[r],
                    )
                )
            by {
                assert(r < i as int);
            }
            assert forall|r: int, s: int| #![auto]
                0 <= r < s < resources.len()
                    implies crate::verification::resource_pair_disjoint(
                        resources[r],
                        resources[s],
                    )
            by {
            }
            assert forall|r: int, s: int| #![auto]
                0 <= r < resources.len()
                    && 0 <= s < resources.len()
                    && r != s
                    && crate::verification::resource_snapshot_valid(
                        next_resources[r],
                    )
                    && crate::verification::resource_snapshot_valid(
                        next_resources[s],
                    )
                    implies {
                        &&& next_resources[r].id != next_resources[s].id
                        &&& !crate::verification::physical_range_overlaps(
                            next_resources[r].range,
                            next_resources[s].range,
                        )
                    }
            by {
                assert(crate::verification::same_resource_spec(
                    next_resources[r],
                    resources[r],
                ));
                assert(crate::verification::same_resource_spec(
                    next_resources[s],
                    resources[s],
                ));
                if r < s {
                    assert(crate::verification::resource_pair_disjoint(
                        resources[r],
                        resources[s],
                    ));
                } else {
                    assert(crate::verification::resource_pair_disjoint(
                        resources[s],
                        resources[r],
                    ));
                }
            }
            assert forall|r: int| #![auto]
                resources.len() <= r < MAX_RESOURCES implies {
                    crate::verification::resource_snapshot_empty(
                        next_resources[r],
                    )
                }
            by {
            }
            assert forall|r: int| #![auto]
                0 <= r < MAX_RESOURCES implies (
                    crate::verification::resource_snapshot_empty(
                        next_resources[r],
                    ) || crate::verification::resource_snapshot_valid(
                        next_resources[r],
                    )
                )
            by {
                if r < resources.len() as int {
                    assert(crate::verification::resource_snapshot_valid(
                        next_resources[r],
                    ));
                } else {
                    assert(crate::verification::resource_snapshot_empty(
                        next_resources[r],
                    ));
                }
            }
            assert forall|r: int, q: int| #![auto]
                0 <= r < MAX_RESOURCES
                    && 0 <= q < MAX_RESOURCES
                    && r != q
                    && crate::verification::resource_snapshot_valid(
                        next_resources[r],
                    )
                    && crate::verification::resource_snapshot_valid(
                        next_resources[q],
                    )
                    implies {
                        &&& next_resources[r].id != next_resources[q].id
                        &&& !crate::verification::physical_range_overlaps(
                            next_resources[r].range,
                            next_resources[q].range,
                        )
                    }
            by {
                if r < resources.len() as int && q < resources.len() as int {
                    assert(crate::verification::same_resource_spec(
                        next_resources[r],
                        resources[r],
                    ));
                    assert(crate::verification::same_resource_spec(
                        next_resources[q],
                        resources[q],
                    ));
                    if r < q {
                        assert(crate::verification::resource_pair_disjoint(
                            resources[r],
                            resources[q],
                        ));
                    } else {
                        assert(crate::verification::resource_pair_disjoint(
                            resources[q],
                            resources[r],
                        ));
                    }
                } else if r >= resources.len() as int {
                    assert(crate::verification::resource_snapshot_empty(
                        next_resources[r],
                    ));
                    assert(!crate::verification::resource_snapshot_valid(
                        next_resources[r],
                    ));
                } else {
                    assert(crate::verification::resource_snapshot_empty(
                        next_resources[q],
                    ));
                    assert(!crate::verification::resource_snapshot_valid(
                        next_resources[q],
                    ));
                }
            }
            assert forall|r: int| #![auto]
                0 <= r < MAX_ALLOCATIONS implies {
                    &&& crate::verification::allocation_empty(
                        next_slots[r].allocation,
                    )
                    &&& next_slots[r].generation == 0
                }
            by {
            }
            assert forall|r: int| #![auto]
                0 <= r < MAX_ALLOCATIONS implies {
                    ||| crate::verification::allocation_empty(
                        next_slots[r].allocation,
                    )
                    ||| crate::verification::allocation_layout_valid(
                        next_slots[r].allocation,
                    )
                }
            by {
                assert(crate::verification::allocation_empty(
                    next_slots[r].allocation,
                ));
            }
            assert forall|r: int| #![auto]
                0 <= r < MAX_ALLOCATIONS implies !crate::verification::allocation_layout_valid(
                    next_slots[r].allocation,
                )
            by {
                assert(crate::verification::allocation_empty(
                    next_slots[r].allocation,
                ));
            }
            assert forall|r: int, q: int| #![auto]
                0 <= r < MAX_ALLOCATIONS
                    && 0 <= q < MAX_ALLOCATIONS
                    && r != q
                    && crate::verification::allocation_layout_valid(
                        next_slots[r].allocation,
                    )
                    && crate::verification::allocation_layout_valid(
                        next_slots[q].allocation,
                    )
                    implies !crate::verification::physical_range_overlaps(
                        next_slots[r].allocation.range,
                        next_slots[q].allocation.range,
                    )
            by {
                assert(crate::verification::allocation_empty(
                    next_slots[r].allocation,
                ));
                assert(!crate::verification::allocation_layout_valid(
                    next_slots[r].allocation,
                ));
            }
            assert forall|r: int| #![auto]
                0 <= r < MAX_ALLOCATIONS
                    implies next_slots[r].generation <= arena_generation
            by {
                assert(next_slots[r].generation == 0);
            }
            assert(crate::verification::resources_slice_valid(resources@));
            assert(crate::verification::resources_slice_unique_disjoint(
                resources@,
            ));
            assert(restore_resources_ready(next_resources, resources@));
            assert(restore_live_prefix(
                next_resources,
                next_slots,
                arena_generation,
                resources@,
                live@,
                self.generation,
                0,
            ));
        }
        let mut k = 0usize;
        #[cfg_attr(
            feature = "verus",
            verus_spec(
                invariant (
                    restore_live_prefix(
                        next_resources,
                        next_slots,
                        arena_generation,
                        resources@,
                        live@,
                        self.generation,
                        k,
                    ) && restore_resources_ready(next_resources, resources@)
                ),
                decreases live.len() - k
            )
        )]
        while k < live.len() {
            let allocation = live[k];
            #[cfg(verus_only)]
            proof! {
                assert(live@[k as int] == allocation);
            }
            let valid = allocation.valid_for(resources);
            if !valid {
                #[cfg(verus_only)]
                proof! {
                    assert forall|idx: int| #![auto]
                        0 <= idx < resources.len() as int implies crate::verification::resource_snapshot_valid(
                            resources@[idx],
                        )
                    by {
                    }
                    assert forall|idx: int, q: int| #![auto]
                        0 <= idx < q < resources.len() as int implies crate::verification::resource_pair_disjoint(
                            resources@[idx],
                            resources@[q],
                        )
                    by {
                    }
                    assert(crate::verification::resources_prefix_checked(
                        resources@,
                        resources.len() as int,
                    ));
                    assert(arena_generation as int
                        == self.generation as int + k as int);
                    assert(self.generation as int + k as int
                        <= u64::MAX as int);
                    assert forall|idx: int| #![auto]
                        0 <= idx < k as int implies crate::verification::allocation_valid_for_slice(
                            resources@,
                            live@[idx],
                        )
                    by {
                    }
                    assert forall|idx: int, q: int| #![auto]
                        0 <= idx < q < k as int implies crate::verification::allocation_pair_disjoint(
                            live@[idx],
                            live@[q],
                        )
                    by {
                    }
                    assert(crate::verification::live_prefix_checked(
                        resources@,
                        live@,
                        k as int,
                    ));
                    assert(!crate::verification::allocation_valid_for_slice(
                        resources@,
                        allocation,
                    ));
                    assert(crate::verification::restore_invalid_snapshot_error(
                        self.generation,
                        resources@,
                        live@,
                    ));
                    assert(same_arena_state(old(self), self));
                }
                return Err(ResourceError::InvalidSnapshot);
            }
            #[cfg(verus_only)]
            proof! {
                assert(crate::verification::allocation_valid_for_slice(
                    resources@,
                    allocation,
                ));
            }
            let mut previous_slot = 0usize;
            #[cfg_attr(
                feature = "verus",
                verus_spec(
                    invariant (
                        previous_slot <= k
                        && k < live.len()
                        && live.len() <= MAX_ALLOCATIONS
                        && restore_live_prefix(
                            next_resources,
                            next_slots,
                            arena_generation,
                            resources@,
                            live@,
                            self.generation,
                            k,
                        )
                        && restore_resources_ready(next_resources, resources@)
                        && crate::verification::allocation_valid_for_slice(
                            resources@,
                            allocation,
                        )
                        && live@[k as int] == allocation
                        && forall|p: int| #![trigger crate::verification::physical_range_overlaps(
                            next_slots[p].allocation.range,
                            allocation.range,
                        )]
                            0 <= p < previous_slot ==> !crate::verification::physical_range_overlaps(
                                next_slots[p].allocation.range,
                                allocation.range,
                            )
                    ),
                    decreases k - previous_slot
                )
            )]
            while previous_slot < k {
                let next_allocation = next_slots[previous_slot].allocation;
                #[cfg(verus_only)]
                proof! {
                    assert(crate::verification::same_allocation_spec(
                        next_allocation,
                        live[previous_slot as int],
                    ));
                    assert(crate::verification::same_allocation_spec(
                        live[previous_slot as int],
                        live[k as int],
                    ) || previous_slot != k);
                }
                if next_allocation.range.overlaps(allocation.range) {
                    #[cfg(verus_only)]
                    proof! {
                        assert(crate::verification::resources_prefix_checked(
                            resources@,
                            resources.len() as int,
                        ));
                        assert(arena_generation as int
                            == self.generation as int + k as int);
                        assert(self.generation as int + k as int
                            <= u64::MAX as int);
                        assert(crate::verification::live_prefix_checked(
                            resources@,
                            live@,
                            k as int,
                        ));
                        assert(crate::verification::allocation_valid_for_slice(
                            resources@,
                            allocation,
                        ));
                        assert(previous_slot < k);
                        assert((k as int) < (live.len() as int));
                        assert(live@[k as int] == allocation);
                        assert(crate::verification::physical_range_overlaps(
                            live@[previous_slot as int].range,
                            live@[k as int].range,
                        ));
                        assert(crate::verification::restore_overlap_error(
                            self.generation,
                            resources@,
                            live@,
                        ));
                        assert(same_arena_state(old(self), self));
                    }
                    return Err(ResourceError::Overlap);
                }
                previous_slot += 1;
            }
            #[cfg(verus_only)]
            proof! {
                assert(previous_slot as int == k as int);
                assert(restore_live_prefix(
                    next_resources,
                    next_slots,
                    arena_generation,
                    resources@,
                    live@,
                    self.generation,
                    k,
                ));
                assert forall|p: int| #![trigger crate::verification::physical_range_overlaps(
                    next_slots[p].allocation.range,
                    allocation.range,
                )]
                    0 <= p < previous_slot ==> !crate::verification::physical_range_overlaps(
                        next_slots[p].allocation.range,
                        allocation.range,
                    )
                by {
                }
                assert forall|p: int| #![trigger crate::verification::physical_range_overlaps(
                    next_slots[p].allocation.range,
                    allocation.range,
                )]
                    0 <= p < k as int implies !crate::verification::physical_range_overlaps(
                        next_slots[p].allocation.range,
                        allocation.range,
                    )
                by {
                }
            }
            // Detached or truncated arenas still have live objects. Keep those
            // slots independently of capacity so they can be forwarded/retired.
            let next_generation = match arena_generation.checked_add(1) {
                Some(generation) => generation,
                None => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(arena_generation == u64::MAX);
                        assert(arena_generation as int
                            == self.generation as int + k as int);
                        assert((k as int) < live.len());
                        assert(previous_slot as int == k as int);
                        assert(crate::verification::resources_prefix_checked(
                            resources@,
                            resources.len() as int,
                        ));
                        assert(crate::verification::live_prefix_checked(
                            resources@,
                            live@,
                            k as int,
                        ));
                        assert(crate::verification::allocation_valid_for_slice(
                            resources@,
                            allocation,
                        ));
                        assert forall|idx: int| #![trigger crate::verification::physical_range_overlaps(
                            live@[idx].range,
                            allocation.range,
                        )]
                            0 <= idx < k as int implies !crate::verification::physical_range_overlaps(
                                live@[idx].range,
                                allocation.range,
                            )
                        by {
                            assert(crate::verification::same_allocation_spec(
                                next_slots[idx].allocation,
                                live[idx],
                            ));
                        }
                        assert forall|idx: int, q: int| #![auto]
                            0 <= idx < q <= k as int implies crate::verification::allocation_pair_disjoint(
                                live@[idx],
                                live@[q],
                            )
                        by {
                            if q < k as int {
                            } else {
                                assert(q == k as int);
                                assert(live@[k as int] == allocation);
                                assert(!crate::verification::physical_range_overlaps(
                                    live@[idx].range,
                                    allocation.range,
                                ));
                            }
                        }
                        assert(crate::verification::live_prefix_checked(
                            resources@,
                            live@,
                            k as int + 1,
                        ));
                        assert(crate::verification::restore_capacity_error(
                            self.generation,
                            resources@,
                            live@,
                        ));
                        assert(same_arena_state(old(self), self));
                    }
                    return Err(ResourceError::Capacity);
                }
            };
            arena_generation = next_generation;
            next_slots[k] = Slot {
                allocation,
                generation: next_generation,
            };
            #[cfg(verus_only)]
            proof! {
                assert(crate::verification::same_allocation_spec(
                    next_slots[k as int].allocation,
                    allocation,
                ));
                assert(next_slots[k as int].generation as int
                    == self.generation as int + 1 + k as int);
                assert forall|l: int| #![auto]
                    k + 1 <= l < MAX_ALLOCATIONS implies {
                        &&& crate::verification::allocation_empty(
                            next_slots[l].allocation,
                        )
                        &&& next_slots[l].generation == 0
                    } by {
                }
                assert forall|l: int| #![auto]
                    0 <= l < k + 1 implies {
                        &&& crate::verification::same_allocation_spec(
                            next_slots[l].allocation,
                            live[l],
                        )
                        &&& next_slots[l].generation as int
                            == self.generation as int + 1 + l
                    } by {
                    if l == k {
                        assert(crate::verification::same_allocation_spec(
                            next_slots[k as int].allocation,
                            allocation,
                        ));
                    }
                }
                assert forall|l: int| #![auto]
                    0 <= l < k + 1 implies next_slots[l].generation as int
                        == self.generation as int + 1 + l
                by {
                    if l == k {
                        assert(next_slots[k as int].generation as int
                            == self.generation as int + 1 + k as int);
                    }
                }
                assert forall|p: int| #![trigger crate::verification::physical_range_overlaps(
                    next_slots[p].allocation.range,
                    allocation.range,
                )]
                    0 <= p < k as int implies !crate::verification::physical_range_overlaps(
                        next_slots[p].allocation.range,
                        allocation.range,
                    )
                by {
                }
                assert forall|l: int| #![auto]
                    0 <= l < k + 1 implies crate::verification::allocation_valid_for_slice(
                        resources@,
                        live[l],
                    )
                by {
                    if l == k {
                        assert(crate::verification::same_allocation_spec(
                            live[k as int],
                            allocation,
                        ));
                        assert(crate::verification::allocation_valid_for_slice(
                            resources@,
                            allocation,
                        ));
                    }
                }
                assert forall|l: int, l2: int| #![auto]
                    0 <= l < k + 1 && 0 <= l2 < k + 1 && l != l2
                        implies crate::verification::allocation_pair_disjoint(
                            live[l],
                            live[l2],
                        ) by {
                    assert(crate::verification::live_prefix_checked(
                        resources@,
                        live@,
                        k as int,
                    ));
                    if l == k || l2 == k {
                        let other = if l == k { l2 } else { l };
                        assert(crate::verification::same_allocation_spec(
                            next_slots[other].allocation,
                            live[other],
                        ));
                        assert(crate::verification::allocation_valid_for_slice(
                            resources@,
                            live[other],
                        ));
                        assert(crate::verification::allocation_valid_for_slice(
                            resources@,
                            allocation,
                        ));
                        assert(!crate::verification::physical_range_overlaps(
                            next_slots[other].allocation.range,
                            allocation.range,
                        ));
                        assert(!crate::verification::physical_range_overlaps(
                            live[l].range,
                            live[l2].range,
                        ));
                    } else {
                        if l < l2 {
                            assert(crate::verification::allocation_pair_disjoint(
                                live[l],
                                live[l2],
                            ));
                        } else {
                            assert(crate::verification::allocation_pair_disjoint(
                                live[l2],
                                live[l],
                            ));
                            assert(!crate::verification::physical_range_overlaps(
                                live[l2].range,
                                live[l].range,
                            ));
                            assert(!crate::verification::physical_range_overlaps(
                                live[l].range,
                                live[l2].range,
                            ));
                            assert(crate::verification::allocation_pair_disjoint(
                                live[l],
                                live[l2],
                            ));
                        }
                    }
                }
                assert(arena_generation as int
                    == self.generation as int + k as int + 1);
                assert forall|l: int| #![auto]
                    0 <= l < MAX_ALLOCATIONS implies (
                        crate::verification::allocation_empty(
                            next_slots[l].allocation,
                        ) || crate::verification::allocation_layout_valid(
                            next_slots[l].allocation,
                        )
                    )
                by {
                    if l == k as int {
                        assert(crate::verification::allocation_layout_valid(
                            next_slots[k as int].allocation,
                        ));
                    } else if l < k as int {
                        assert(crate::verification::allocation_valid_for_slice(
                            resources@,
                            live[l],
                        ));
                        assert(crate::verification::allocation_layout_valid(
                            live[l],
                        ));
                        assert(crate::verification::same_allocation_spec(
                            next_slots[l].allocation,
                            live[l],
                        ));
                    } else {
                        assert(crate::verification::allocation_empty(
                            next_slots[l].allocation,
                        ));
                    }
                }
                assert forall|l: int, l2: int| #![auto]
                    0 <= l < l2 < MAX_ALLOCATIONS
                        && crate::verification::allocation_layout_valid(
                            next_slots[l].allocation,
                        )
                        && crate::verification::allocation_layout_valid(
                            next_slots[l2].allocation,
                        )
                        implies !crate::verification::physical_range_overlaps(
                            next_slots[l].allocation.range,
                            next_slots[l2].allocation.range,
                        )
                by {
                    if l == k as int {
                        assert(crate::verification::same_allocation_spec(
                            next_slots[l].allocation,
                            allocation,
                        ));
                        assert(crate::verification::same_allocation_spec(
                            next_slots[l2].allocation,
                            live[l2],
                        ));
                    } else if l2 == k as int {
                        assert(crate::verification::same_allocation_spec(
                            next_slots[l].allocation,
                            live[l],
                        ));
                        assert(crate::verification::same_allocation_spec(
                            next_slots[l2].allocation,
                            allocation,
                        ));
                    } else {
                        assert(crate::verification::same_allocation_spec(
                            next_slots[l].allocation,
                            live[l],
                        ));
                        assert(crate::verification::same_allocation_spec(
                            next_slots[l2].allocation,
                            live[l2],
                        ));
                    }
                    assert(crate::verification::allocation_pair_disjoint(
                        live[l],
                        live[l2],
                    ));
                }
                assert forall|l: int| #![auto]
                    0 <= l < MAX_ALLOCATIONS
                        implies next_slots[l].generation <= arena_generation
                by {
                    if l == k as int {
                        assert(next_slots[l].generation == arena_generation);
                    } else if l < k as int {
                        assert(next_slots[l].generation as int
                            == self.generation as int + 1 + l);
                    } else {
                        assert(next_slots[l].generation == 0);
                    }
                }
                assert(restore_resources_ready(next_resources, resources@));
                assert forall|r: int| #![auto]
                    0 <= r < MAX_RESOURCES implies (
                        crate::verification::resource_snapshot_empty(
                            next_resources[r],
                        ) || crate::verification::resource_snapshot_valid(
                            next_resources[r],
                        )
                    )
                by {
                    if r < resources.len() as int {
                        assert(crate::verification::same_resource_spec(
                            next_resources[r],
                            resources[r],
                        ));
                        assert(crate::verification::resource_snapshot_valid(
                            resources[r],
                        ));
                    } else {
                        assert(crate::verification::resource_snapshot_empty(
                            next_resources[r],
                        ));
                    }
                }
                assert forall|r: int, s: int| #![auto]
                    0 <= r < MAX_RESOURCES
                        && 0 <= s < MAX_RESOURCES
                        && r != s
                        && crate::verification::resource_snapshot_valid(
                            next_resources[r],
                        )
                        && crate::verification::resource_snapshot_valid(
                            next_resources[s],
                        )
                        implies {
                            &&& next_resources[r].id != next_resources[s].id
                            &&& !crate::verification::physical_range_overlaps(
                                next_resources[r].range,
                                next_resources[s].range,
                            )
                        }
                by {
                    assert(r < resources.len() as int);
                    assert(s < resources.len() as int);
                    assert(crate::verification::same_resource_spec(
                        next_resources[r],
                        resources[r],
                    ));
                    assert(crate::verification::same_resource_spec(
                        next_resources[s],
                        resources[s],
                    ));
                    assert(crate::verification::resource_snapshot_valid(
                        resources[r],
                    ));
                    assert(crate::verification::resource_snapshot_valid(
                        resources[s],
                    ));
                    if r < s {
                        assert(crate::verification::resource_pair_disjoint(
                            resources[r],
                            resources[s],
                        ));
                    } else {
                        assert(crate::verification::resource_pair_disjoint(
                            resources[s],
                            resources[r],
                        ));
                    }
                }
                assert(restore_live_prefix(
                    next_resources,
                    next_slots,
                    arena_generation,
                    resources@,
                    live@,
                    self.generation,
                    (k + 1) as usize,
                ));
            }
            k += 1;
        }
        #[cfg(verus_only)]
        proof! {
            assert(crate::verification::restore_inputs_acceptable(
                self.generation,
                resources@,
                live@,
            ));
            assert(restore_live_prefix(
                next_resources,
                next_slots,
                arena_generation,
                resources@,
                live@,
                self.generation,
                live.len(),
            ));
            assert(restore_resources_ready(next_resources, resources@));
            assert(arena_generation as int
                == self.generation as int + live.len() as int);
            assert(resources_empty_tail_prefix(next_resources));
            assert forall|slot: int, r: int| #![auto]
                0 <= slot < MAX_ALLOCATIONS
                    && 0 <= r < MAX_RESOURCES
                    && crate::verification::allocation_layout_valid(
                        next_slots[slot].allocation,
                    )
                    implies crate::verification::resource_allows_allocation(
                        next_resources[r],
                        next_slots[slot].allocation,
                    )
            by {
                if slot < live.len() as int {
                    assert(crate::verification::same_allocation_spec(
                        next_slots[slot].allocation,
                        live[slot],
                    ));
                    assert(crate::verification::allocation_valid_for_slice(
                        resources@,
                        live[slot],
                    ));
                    if r < resources.len() as int {
                        assert(crate::verification::same_resource_spec(
                            next_resources[r],
                            resources[r],
                        ));
                        assert(crate::verification::resource_allows_allocation(
                            resources[r],
                            live[slot],
                        ));
                        assert(crate::verification::resource_allows_allocation(
                            next_resources[r],
                            next_slots[slot].allocation,
                        ));
                    } else {
                        assert(crate::verification::resource_snapshot_empty(
                            next_resources[r],
                        ));
                        crate::verification::lemma_empty_resource_allows_allocation(
                            next_resources[r],
                            next_slots[slot].allocation,
                        );
                    }
                } else {
                    assert(crate::verification::allocation_empty(
                        next_slots[slot].allocation,
                    ));
                    assert(!crate::verification::allocation_layout_valid(
                        next_slots[slot].allocation,
                    ));
                }
            }
            assert(slots_allowed_by_resources(
                next_resources,
                next_slots,
            ));
            assert forall|l: int| #![auto]
                0 <= l < MAX_ALLOCATIONS implies next_slots[l].generation <= arena_generation
            by {
                if l < live.len() as int {
                    assert(crate::verification::same_allocation_spec(
                        next_slots[l].allocation,
                        live[l],
                    ));
                    assert(next_slots[l].generation as int
                        == self.generation as int + 1 + l);
                } else {
                    assert(next_slots[l].generation == 0);
                }
            }
            assert forall|r: int| #![auto]
                0 <= r < MAX_RESOURCES implies (
                    crate::verification::resource_snapshot_empty(
                        next_resources[r],
                    ) || crate::verification::resource_snapshot_valid(
                        next_resources[r],
                    )
                )
            by {
                if r < resources.len() as int {
                    assert(crate::verification::same_resource_spec(
                        next_resources[r],
                        resources[r],
                    ));
                    assert(crate::verification::resource_snapshot_valid(
                        resources[r],
                    ));
                } else {
                    assert(crate::verification::resource_snapshot_empty(
                        next_resources[r],
                    ));
                }
            }
            assert forall|r: int, q: int| #![auto]
                0 <= r < MAX_RESOURCES
                    && 0 <= q < MAX_RESOURCES
                    && r != q
                    && crate::verification::resource_snapshot_valid(
                        next_resources[r],
                    )
                    && crate::verification::resource_snapshot_valid(
                        next_resources[q],
                    )
                    implies {
                        &&& next_resources[r].id != next_resources[q].id
                        &&& !crate::verification::physical_range_overlaps(
                            next_resources[r].range,
                            next_resources[q].range,
                        )
                    }
            by {
                assert(r < resources.len() as int);
                assert(q < resources.len() as int);
                assert(crate::verification::same_resource_spec(
                    next_resources[r],
                    resources[r],
                ));
                assert(crate::verification::same_resource_spec(
                    next_resources[q],
                    resources[q],
                ));
                if r < q {
                    assert(crate::verification::resource_pair_disjoint(
                        resources[r],
                        resources[q],
                    ));
                } else {
                    assert(crate::verification::resource_pair_disjoint(
                        resources[q],
                        resources[r],
                    ));
                }
            }
            assert forall|l: int| #![auto]
                0 <= l < MAX_ALLOCATIONS implies (
                    crate::verification::allocation_empty(
                        next_slots[l].allocation,
                    ) || crate::verification::allocation_layout_valid(
                        next_slots[l].allocation,
                    )
                )
            by {
                if l < live.len() as int {
                    assert(crate::verification::same_allocation_spec(
                        next_slots[l].allocation,
                        live[l],
                    ));
                    assert(crate::verification::live_prefix_checked(
                        resources@,
                        live@,
                        live.len() as int,
                    ));
                    assert(crate::verification::allocation_valid_for_slice(
                        resources@,
                        live[l],
                    ));
                    assert(crate::verification::allocation_layout_valid(
                        live[l],
                    ));
                } else {
                    assert(crate::verification::allocation_empty(
                        next_slots[l].allocation,
                    ));
                }
            }
            assert forall|l: int, q: int| #![auto]
                0 <= l < MAX_ALLOCATIONS
                    && 0 <= q < MAX_ALLOCATIONS
                    && l != q
                    && crate::verification::allocation_layout_valid(
                        next_slots[l].allocation,
                    )
                    && crate::verification::allocation_layout_valid(
                        next_slots[q].allocation,
                    )
                    implies !crate::verification::physical_range_overlaps(
                        next_slots[l].allocation.range,
                        next_slots[q].allocation.range,
                    )
            by {
                assert(l < live.len() as int);
                assert(q < live.len() as int);
                assert(crate::verification::same_allocation_spec(
                    next_slots[l].allocation,
                    live[l],
                ));
                assert(crate::verification::same_allocation_spec(
                    next_slots[q].allocation,
                    live[q],
                ));
                assert(crate::verification::live_prefix_checked(
                    resources@,
                    live@,
                    live.len() as int,
                ));
                if l < q {
                    assert(crate::verification::allocation_pair_disjoint(
                        live[l],
                        live[q],
                    ));
                } else {
                    assert(crate::verification::allocation_pair_disjoint(
                        live[q],
                        live[l],
                    ));
                    assert(!crate::verification::physical_range_overlaps(
                        live[q].range,
                        live[l].range,
                    ));
                    assert(!crate::verification::physical_range_overlaps(
                        live[l].range,
                        live[q].range,
                    ));
                    assert(crate::verification::allocation_pair_disjoint(
                        live[l],
                        live[q],
                    ));
                }
            }
        }
        *self = Self {
            resources: next_resources,
            slots: next_slots,
            generation: arena_generation,
        };
        #[cfg(verus_only)]
        proof! {
            assert forall|i: int, j: int| #![auto]
                0 <= i < j < MAX_RESOURCES
                    && crate::verification::resource_snapshot_empty(
                        self.resources[i],
                    )
                    implies crate::verification::resource_snapshot_empty(
                        self.resources[j],
                    )
            by {
                if i < resources.len() as int {
                    assert(crate::verification::same_resource_spec(
                        self.resources[i],
                        resources[i],
                    ));
                    assert(crate::verification::resource_snapshot_valid(
                        resources[i],
                    ));
                    assert(!crate::verification::resource_snapshot_empty(
                        resources[i],
                    ));
                } else if j < resources.len() as int {
                    assert(false);
                } else {
                    assert(crate::verification::resource_snapshot_empty(
                        self.resources[j],
                    ));
                }
            }
            assert forall|slot: int, r: int| #![auto]
                0 <= slot < MAX_ALLOCATIONS
                    && 0 <= r < MAX_RESOURCES
                    && crate::verification::allocation_layout_valid(
                        self.slots[slot].allocation,
                    )
                    implies crate::verification::resource_allows_allocation(
                        self.resources[r],
                        self.slots[slot].allocation,
                    )
            by {
                if slot < live.len() as int {
                    assert(crate::verification::same_allocation_spec(
                        self.slots[slot].allocation,
                        live[slot],
                    ));
                    assert(crate::verification::allocation_valid_for_slice(
                        resources@,
                        live[slot],
                    ));
                    if r < resources.len() as int {
                        assert(crate::verification::same_resource_spec(
                            self.resources[r],
                            resources[r],
                        ));
                        assert(crate::verification::resource_allows_allocation(
                            resources[r],
                            live[slot],
                        ));
                        assert(crate::verification::resource_allows_allocation(
                            self.resources[r],
                            self.slots[slot].allocation,
                        ));
                    } else {
                        assert(crate::verification::resource_snapshot_empty(
                            self.resources[r],
                        ));
                        crate::verification::lemma_empty_resource_allows_allocation(
                            self.resources[r],
                            self.slots[slot].allocation,
                        );
                    }
                } else {
                    assert(crate::verification::allocation_empty(
                        self.slots[slot].allocation,
                    ));
                    assert(!crate::verification::allocation_layout_valid(
                        self.slots[slot].allocation,
                    ));
                }
            }
            assert(slots_allowed_by_resources(
                self.resources,
                self.slots,
            ));
            assert(crate::verification::restore_inputs_acceptable(
                old(self).generation,
                resources@,
                live@,
            ));
            assert(self.generation as int
                == old(self).generation as int + live.len() as int);
            assert forall|i: int| #![auto]
                0 <= i < resources.len() implies (
                    crate::verification::same_resource_spec(
                        self.resources[i],
                        resources[i],
                    )
                )
            by {
            }
            assert forall|i: int| #![auto]
                resources.len() <= i < MAX_RESOURCES implies {
                    crate::verification::resource_snapshot_empty(
                        self.resources[i],
                    )
                }
            by {
            }
            assert forall|i: int| #![auto]
                0 <= i < live.len() implies {
                    &&& crate::verification::same_allocation_spec(
                        self.slots[i].allocation,
                        live[i],
                    )
                    &&& self.slots[i].generation as int
                        == old(self).generation as int + 1 + i
                }
            by {
            }
            assert forall|i: int| #![auto]
                live.len() <= i < MAX_ALLOCATIONS implies {
                    &&& crate::verification::allocation_empty(
                        self.slots[i].allocation,
                    )
                    &&& self.slots[i].generation == 0
                }
            by {
            }
            assert(crate::verification::resources_slice_valid(resources@));
            assert forall|r: int| #![auto]
                0 <= r < MAX_RESOURCES implies (
                    crate::verification::resource_snapshot_empty(
                        self.resources[r],
                    ) || crate::verification::resource_snapshot_valid(
                        self.resources[r],
                    )
                )
            by {
                if r < resources.len() as int {
                    assert(crate::verification::same_resource_spec(
                        self.resources[r],
                        resources[r],
                    ));
                    assert(crate::verification::resource_snapshot_valid(
                        resources[r],
                    ));
                } else {
                    assert(crate::verification::resource_snapshot_empty(
                        self.resources[r],
                    ));
                }
            }
            assert forall|r: int, q: int| #![trigger crate::verification::resource_snapshot_valid(self.resources[r]), crate::verification::resource_snapshot_valid(self.resources[q])]
                0 <= r < MAX_RESOURCES
                    && 0 <= q < MAX_RESOURCES
                    && r != q
                    && crate::verification::resource_snapshot_valid(
                        self.resources[r],
                    )
                    && crate::verification::resource_snapshot_valid(
                        self.resources[q],
                    )
                    implies {
                        &&& self.resources[r].id != self.resources[q].id
                        &&& !crate::verification::physical_range_overlaps(
                            self.resources[r].range,
                            self.resources[q].range,
                        )
                    }
            by {
                assert(r < resources.len() as int);
                assert(q < resources.len() as int);
                assert(crate::verification::same_resource_spec(
                    self.resources[r],
                    resources[r],
                ));
                assert(crate::verification::same_resource_spec(
                    self.resources[q],
                    resources[q],
                ));
                if r < q {
                    assert(crate::verification::resource_pair_disjoint(
                        resources[r],
                        resources[q],
                    ));
                } else {
                    assert(crate::verification::resource_pair_disjoint(
                        resources[q],
                        resources[r],
                    ));
                }
            }
            assert forall|l: int| #![auto]
                0 <= l < MAX_ALLOCATIONS implies (
                    crate::verification::allocation_empty(
                        self.slots[l].allocation,
                    ) || crate::verification::allocation_layout_valid(
                        self.slots[l].allocation,
                    )
                )
            by {
                if l < live.len() as int {
                    assert(crate::verification::same_allocation_spec(
                        self.slots[l].allocation,
                        live[l],
                    ));
                    assert(crate::verification::live_prefix_checked(
                        resources@,
                        live@,
                        live.len() as int,
                    ));
                    assert(crate::verification::allocation_valid_for_slice(
                        resources@,
                        live[l],
                    ));
                    assert(crate::verification::allocation_layout_valid(
                        live[l],
                    ));
                } else {
                    assert(crate::verification::allocation_empty(
                        self.slots[l].allocation,
                    ));
                }
            }
            assert forall|l: int, q: int| #![auto]
                0 <= l < MAX_ALLOCATIONS
                    && 0 <= q < MAX_ALLOCATIONS
                    && l != q
                    && crate::verification::allocation_layout_valid(
                        self.slots[l].allocation,
                    )
                    && crate::verification::allocation_layout_valid(
                        self.slots[q].allocation,
                    )
                    implies !crate::verification::physical_range_overlaps(
                        self.slots[l].allocation.range,
                        self.slots[q].allocation.range,
                    )
            by {
                assert(l < live.len() as int);
                assert(q < live.len() as int);
                assert(crate::verification::same_allocation_spec(
                    self.slots[l].allocation,
                    live[l],
                ));
                assert(crate::verification::same_allocation_spec(
                    self.slots[q].allocation,
                    live[q],
                ));
                assert(crate::verification::live_prefix_checked(
                    resources@,
                    live@,
                    live.len() as int,
                ));
                if l < q {
                    assert(crate::verification::allocation_pair_disjoint(
                        live[l],
                        live[q],
                    ));
                } else {
                    assert(crate::verification::allocation_pair_disjoint(
                        live[q],
                        live[l],
                    ));
                    assert(!crate::verification::physical_range_overlaps(
                        live[q].range,
                        live[l].range,
                    ));
                    assert(!crate::verification::physical_range_overlaps(
                        live[l].range,
                        live[q].range,
                    ));
                    assert(crate::verification::allocation_pair_disjoint(
                        live[l],
                        live[q],
                    ));
                }
            }
            assert forall|l: int| #![auto]
                0 <= l < MAX_ALLOCATIONS
                    implies self.slots[l].generation <= self.generation
            by {
                if l < live.len() as int {
                    assert(crate::verification::same_allocation_spec(
                        self.slots[l].allocation,
                        live[l],
                    ));
                    assert(self.slots[l].generation as int
                        == old(self).generation as int + 1 + l);
                    assert(self.generation as int
                        == old(self).generation as int + live.len() as int);
                } else {
                    assert(self.slots[l].generation == 0);
                }
            }
            assert(arena_invariant(self));
        }
        Ok(())
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(
        ret => requires
            arena_invariant(old(self)),
            crate::verification::allocation_layout_valid(allocation),
            forall|r: int| #![auto]
                0 <= r < MAX_RESOURCES
                    && crate::verification::resource_snapshot_valid(
                        old(self).resources[r],
                    )
                    ==> crate::verification::resource_allows_allocation(
                        old(self).resources[r],
                        allocation,
                    ),
        ensures
                #[verifier::proof_note("boot_resource_insert")]
                insert_contract(old(self), final(self), allocation, ret)
        )
    )]
    fn insert(&mut self, allocation: AllocationSnapshot) -> Result<(usize, u64), ResourceError> {
        let mut i = 0usize;
        #[cfg_attr(
            feature = "verus",
            verus_spec(
                invariant (
                    i <= MAX_ALLOCATIONS
                    && arena_invariant(self)
                    && crate::verification::allocation_layout_valid(
                        allocation,
                    )
                    && forall|j: int| #![auto]
                        0 <= j < i ==> !crate::verification::physical_range_overlaps(
                            self.slots[j].allocation.range,
                            allocation.range,
                        )
                ),
                decreases MAX_ALLOCATIONS - i
            )
        )]
        while i < MAX_ALLOCATIONS {
            if self.slots[i].allocation.range.overlaps(allocation.range) {
                return Err(ResourceError::Overlap);
            }
            i += 1;
        }
        let mut index = 0usize;
        #[cfg_attr(
            feature = "verus",
            verus_spec(
                invariant (
                    index <= MAX_ALLOCATIONS
                    && arena_invariant(self)
                    && crate::verification::allocation_layout_valid(
                        allocation,
                    )
                    && forall|j: int| #![auto]
                        0 <= j < MAX_ALLOCATIONS
                            ==> !crate::verification::physical_range_overlaps(
                                self.slots[j].allocation.range,
                                allocation.range,
                            )
                    && forall|j: int| #![auto]
                        0 <= j < index ==> !crate::verification::allocation_empty(
                            self.slots[j].allocation,
                        )
                ),
                decreases MAX_ALLOCATIONS - index
            )
        )]
        while index < MAX_ALLOCATIONS && self.slots[index].allocation.resource_id != 0 {
            index += 1;
        }
        if index >= MAX_ALLOCATIONS {
            return Err(ResourceError::Capacity);
        }
        #[cfg(verus_only)]
        proof! {
            assert(crate::verification::allocation_empty(
                self.slots[index as int].allocation,
            ));
        }
        let next_generation = match self.generation.checked_add(1) {
            Some(generation) => generation,
            None => return Err(ResourceError::Capacity),
        };
        self.generation = next_generation;
        self.slots[index] = Slot {
            allocation,
            generation: self.generation,
        };
        #[cfg(verus_only)]
        proof! {
            assert(crate::verification::allocation_layout_valid(allocation));
            assert(crate::verification::same_allocation_spec(
                self.slots[index as int].allocation,
                allocation,
            ));
            assert forall|j: int| #![auto]
                0 <= j < MAX_ALLOCATIONS implies (
                    crate::verification::allocation_empty(
                        self.slots[j].allocation,
                    ) || crate::verification::allocation_layout_valid(
                        self.slots[j].allocation,
                    )
                )
            by {
                if j == index as int {
                    assert(crate::verification::allocation_layout_valid(
                        allocation,
                    ));
                }
            }
            assert forall|j: int, l: int|
                0 <= j < MAX_ALLOCATIONS
                    && 0 <= l < MAX_ALLOCATIONS
                    && j != l
                    && crate::verification::allocation_layout_valid(
                        self.slots[j].allocation,
                    )
                    && crate::verification::allocation_layout_valid(
                        self.slots[l].allocation,
                    )
                    implies !crate::verification::physical_range_overlaps(
                        self.slots[j].allocation.range,
                        self.slots[l].allocation.range,
                    )
            by {
                if j == index as int {
                    assert(!crate::verification::physical_range_overlaps(
                        self.slots[l].allocation.range,
                        allocation.range,
                    ));
                } else if l == index as int {
                    assert(!crate::verification::physical_range_overlaps(
                        self.slots[j].allocation.range,
                        allocation.range,
                    ));
                }
            }
            assert(arena_invariant_pub(old(self)));
            assert forall|j: int| #![auto]
                0 <= j < MAX_ALLOCATIONS && j != index as int
                    implies crate::verification::same_slot_spec(
                        self.slots[j],
                        old(self).slots[j],
                    )
            by {
            }
            assert forall|j: int| #![auto]
                0 <= j < MAX_ALLOCATIONS
                    implies {
                        ||| crate::verification::allocation_empty(
                            self.slots[j].allocation,
                        )
                        ||| crate::verification::allocation_layout_valid(
                            self.slots[j].allocation,
                        )
                    }
            by {
                if j == index as int {
                    assert(crate::verification::allocation_layout_valid(
                        allocation,
                    ));
                } else {
                    assert(crate::verification::same_slot_spec(
                        self.slots[j],
                        old(self).slots[j],
                    ));
                }
            }
            assert forall|j: int, l: int| #![auto]
                0 <= j < MAX_ALLOCATIONS
                    && 0 <= l < MAX_ALLOCATIONS
                    && j != l
                    && crate::verification::allocation_layout_valid(
                        self.slots[j].allocation,
                    )
                    && crate::verification::allocation_layout_valid(
                        self.slots[l].allocation,
                    )
                    implies !crate::verification::physical_range_overlaps(
                        self.slots[j].allocation.range,
                        self.slots[l].allocation.range,
                    )
            by {
                if j == index as int {
                    assert(!crate::verification::physical_range_overlaps(
                        old(self).slots[l as int].allocation.range,
                        allocation.range,
                    ));
                } else if l == index as int {
                    assert(!crate::verification::physical_range_overlaps(
                        old(self).slots[j as int].allocation.range,
                        allocation.range,
                    ));
                } else {
                    assert(crate::verification::same_slot_spec(
                        self.slots[j as int],
                        old(self).slots[j as int],
                    ));
                    assert(crate::verification::same_slot_spec(
                        self.slots[l as int],
                        old(self).slots[l as int],
                    ));
                }
            }
            assert forall|j: int| #![auto]
                0 <= j < MAX_ALLOCATIONS
                    implies self.slots[j].generation <= self.generation
            by {
                if j == index as int {
                    assert(self.slots[j].generation == self.generation);
                } else {
                    assert(crate::verification::same_slot_spec(
                        self.slots[j as int],
                        old(self).slots[j as int],
                    ));
                }
            }
            assert(resources_array_same(
                old(self),
                self,
            ));
            assert(arena_invariant(old(self)));
            assert(resources_well_formed(old(self).resources));
            assert(resources_pairwise_disjoint(old(self).resources));
            assert forall|j: int| #![auto]
                0 <= j < MAX_RESOURCES implies (
                    crate::verification::resource_snapshot_empty(
                        self.resources[j],
                    ) || crate::verification::resource_snapshot_valid(
                        self.resources[j],
                    )
                )
            by {
                assert(crate::verification::same_resource_spec(
                    self.resources[j],
                    old(self).resources[j],
                ));
            }
            assert forall|j: int, l: int| #![auto]
                0 <= j < MAX_RESOURCES
                    && 0 <= l < MAX_RESOURCES
                    && j != l
                    && crate::verification::resource_snapshot_valid(
                        self.resources[j],
                    )
                    && crate::verification::resource_snapshot_valid(
                        self.resources[l],
                    )
                    implies {
                        &&& self.resources[j].id != self.resources[l].id
                        &&& !crate::verification::physical_range_overlaps(
                            self.resources[j].range,
                            self.resources[l].range,
                        )
                    }
            by {
                assert(crate::verification::same_resource_spec(
                    self.resources[j],
                    old(self).resources[j],
                ));
                assert(crate::verification::same_resource_spec(
                    self.resources[l],
                    old(self).resources[l],
                ));
                assert(crate::verification::resource_snapshot_valid(
                    old(self).resources[j],
                ));
                assert(crate::verification::resource_snapshot_valid(
                    old(self).resources[l],
                ));
                lemma_resource_pair_disjoint(
                    old(self).resources,
                    j,
                    l,
                );
                assert(crate::verification::resource_pair_disjoint(
                    old(self).resources[j],
                    old(self).resources[l],
                ));
                assert(old(self).resources[j].id != old(self).resources[l].id);
                assert(!crate::verification::physical_range_overlaps(
                    old(self).resources[j].range,
                    old(self).resources[l].range,
                ));
                assert(self.resources[j].id != self.resources[l].id);
                assert(!crate::verification::physical_range_overlaps(
                    self.resources[j].range,
                    self.resources[l].range,
                ));
            }
            assert(resources_well_formed(self.resources));
            assert(resources_pairwise_disjoint(self.resources));
            assert(resources_empty_tail_prefix(self.resources));
            assert forall|i: int, j: int| #![auto]
                0 <= i < j < MAX_RESOURCES
                    && crate::verification::resource_snapshot_empty(
                        self.resources[i],
                    )
                    implies crate::verification::resource_snapshot_empty(
                        self.resources[j],
                    )
            by {
                assert(crate::verification::same_resource_spec(
                    self.resources[i],
                    old(self).resources[i],
                ));
                assert(crate::verification::same_resource_spec(
                    self.resources[j],
                    old(self).resources[j],
                ));
                assert(crate::verification::resource_snapshot_empty(
                    old(self).resources[i],
                ));
                assert(crate::verification::resource_snapshot_empty(
                    old(self).resources[j],
                ));
            }
            assert(slots_well_formed(self.slots));
            assert(slots_pairwise_disjoint(self.slots));
            assert(slots_generations_bounded(self.slots, self.generation));
            assert forall|i: int, r: int| #![auto]
                0 <= i < MAX_ALLOCATIONS
                    && 0 <= r < MAX_RESOURCES
                    && crate::verification::allocation_layout_valid(
                        self.slots[i].allocation,
                    )
                    implies crate::verification::resource_allows_allocation(
                        self.resources[r],
                        self.slots[i].allocation,
                    )
            by {
                assert(crate::verification::same_resource_spec(
                    self.resources[r],
                    old(self).resources[r],
                ));
                assert(arena_invariant(old(self)));
                if i == index as int {
                    assert(crate::verification::same_allocation_spec(
                        self.slots[i].allocation,
                        allocation,
                    ));
                    if crate::verification::resource_snapshot_valid(
                        old(self).resources[r],
                    ) {
                        assert(crate::verification::resource_allows_allocation(
                            old(self).resources[r],
                            allocation,
                        ));
                        assert(crate::verification::resource_allows_allocation(
                            self.resources[r],
                            self.slots[i].allocation,
                        ));
                    } else {
                        assert(crate::verification::resource_snapshot_empty(
                            old(self).resources[r],
                        ));
                        assert(crate::verification::resource_snapshot_empty(
                            self.resources[r],
                        ));
                        crate::verification::lemma_empty_resource_allows_allocation(
                            self.resources[r],
                            self.slots[i].allocation,
                        );
                    }
                } else {
                    assert(crate::verification::same_slot_spec(
                        self.slots[i],
                        old(self).slots[i],
                    ));
                    assert(crate::verification::allocation_layout_valid(
                        old(self).slots[i].allocation,
                    ));
                    assert(crate::verification::resource_allows_allocation(
                        old(self).resources[r],
                        old(self).slots[i].allocation,
                    ));
                    assert(crate::verification::resource_allows_allocation(
                        self.resources[r],
                        self.slots[i].allocation,
                    ));
                }
            }
            assert(slots_allowed_by_resources(
                self.resources,
                self.slots,
            ));
            assert(arena_invariant(self));
        }
        Ok((index, next_generation))
    }
}

impl BootResourceArena {
    /// Reserves a physical range and returns its slot and generation.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                arena_invariant_pub(self),
            ensures
                #[verifier::proof_note("boot_resource_allocate")]
                allocate_contract(
                    old(self),
                    final(self),
                    id,
                    bytes,
                    alignment,
                    ret,
                )
        )
    )]
    pub fn allocate(
        &mut self,
        id: ResourceId,
        bytes: u64,
        alignment: u64,
    ) -> Result<(PhysicalRange, usize, u64), ResourceError> {
        #[cfg(verus_only)]
        proof! {
            lemma_arena_invariant_pub(self);
            assert(arena_invariant(self));
            assert(super::PAGE_SIZE == 4096);
            assert(crate::verification::is_power_of_two_u64(super::PAGE_SIZE)) by {
                assert((4096u64 & 4095u64) == 0) by (bit_vector);
            }
        }
        if id.0 == 0 || bytes == 0 {
            return Err(ResourceError::InvalidRequest);
        }
        if alignment == 0 || (alignment & (alignment - 1)) != 0 {
            #[cfg(verus_only)]
            proof! {
                assert(alignment == 0 || (alignment & ((alignment - 1) as u64)) != 0);
                assert(!crate::verification::is_power_of_two_u64(alignment));
            }
            return Err(ResourceError::InvalidRequest);
        }
        #[cfg(verus_only)]
        proof! {
            assert(crate::verification::is_power_of_two_u64(alignment));
        }
        let rounded = match bytes.checked_next_multiple_of(super::PAGE_SIZE) {
            Some(rounded) => rounded,
            None => {
                #[cfg(verus_only)]
                proof! {
                    assert(super::PAGE_SIZE > 0);
                    assert(crate::verification::rounded_page_bytes(bytes) is None);
                    assert(same_arena_state(old(self), self));
                    assert(arena_invariant(self));
                }
                return Err(ResourceError::Capacity);
            }
        };
        #[cfg(verus_only)]
        proof! {
            assert(super::PAGE_SIZE > 0);
            assert(rounded as int
                == vstd::std_specs::num::next_multiple_of(
                    bytes as int,
                    super::PAGE_SIZE as int,
                ));
            assert(crate::verification::rounded_page_bytes(bytes) is Some);
            assert(crate::verification::rounded_page_bytes(bytes)->0 == rounded);
            crate::verification::lemma_next_multiple_props(
                bytes as int,
                super::PAGE_SIZE as int,
            );
            assert(crate::verification::page_aligned_value(rounded));
        }
        let align = if alignment > super::PAGE_SIZE {
            alignment
        } else {
            super::PAGE_SIZE
        };
        #[cfg(verus_only)]
        proof! {
            assert(align == crate::verification::alignment_for(alignment));
            assert(align >= super::PAGE_SIZE);
            assert(crate::verification::is_power_of_two_u64(align));
            crate::verification::lemma_power_of_two_page_multiple(align);
            assert(crate::verification::page_aligned_value(align));
            assert(0 < align as int);
        }

        let mut found_resource = false;
        let mut resource_index = 0usize;
        let mut scan_resource = 0usize;
        #[cfg_attr(
            feature = "verus",
            verus_spec(
                invariant (
                    scan_resource <= MAX_RESOURCES
                    && arena_invariant(self)
                    && resource_index < MAX_RESOURCES
                    && (found_resource ==> {
                        &&& resource_index < scan_resource as int
                        &&& self.resources[resource_index as int].id == id.0
                    })
                    && (!found_resource ==> forall|j: int| #![auto]
                        0 <= j < scan_resource as int
                            ==> self.resources[j].id != id.0)
                ),
                decreases MAX_RESOURCES - scan_resource
            )
        )]
        while scan_resource < MAX_RESOURCES {
            if !found_resource && self.resources[scan_resource].id == id.0 {
                resource_index = scan_resource;
                found_resource = true;
            }
            scan_resource += 1;
        }
        if !found_resource {
            #[cfg(verus_only)]
            proof! {
                assert(!resource_present(self, id.0));
                assert(!resource_present(old(self), id.0));
                assert(same_arena_state(old(self), self));
                assert(arena_invariant(self));
            }
            return Err(ResourceError::Unavailable);
        }
        let resource = self.resources[resource_index];
        #[cfg(verus_only)]
        proof! {
            assert(crate::verification::same_resource_spec(
                resource,
                self.resources[resource_index as int],
            ));
            assert(crate::verification::resource_snapshot_valid(resource));
            assert(resource.id == id.0);
            assert(resource_present(self, id.0));
            crate::verification::resource_snapshot_valid_bounds(resource);
            assert(resource.initialized <= resource.range.len);
            assert(resource.range.start as int
                + (resource.range.len as int) <= u64::MAX as int);
            assert(resource.range.start as int
                + (resource.initialized as int) <= u64::MAX as int);
        }
        let mut cursor = resource.range.start + resource.initialized;
        #[cfg(verus_only)]
        proof! {
            assert(cursor as int
                >= resource.range.start as int
                    + resource.initialized as int);
            assert(no_candidate_before(
                self,
                resource,
                rounded,
                align,
                cursor as int,
            ));
        }
        #[cfg_attr(
            feature = "verus",
            verus_spec(
                invariant (
                    cursor <= u64::MAX
                    && id.0 != 0
                    && bytes != 0
                    && crate::verification::is_power_of_two_u64(alignment)
                    && arena_invariant(self)
                    && same_arena_state(old(self), self)
                    && align == crate::verification::alignment_for(alignment)
                    && 0 < align as int
                    && align >= super::PAGE_SIZE
                    && crate::verification::is_power_of_two_u64(align)
                    && crate::verification::page_aligned_value(align)
                    && crate::verification::page_aligned_value(rounded)
                    && rounded > 0
                    && rounded as int
                        == vstd::std_specs::num::next_multiple_of(
                            bytes as int,
                            super::PAGE_SIZE as int,
                        )
                    && crate::verification::rounded_page_bytes(bytes) is Some
                    && crate::verification::rounded_page_bytes(bytes)->0 == rounded
                    && resource_present(self, id.0)
                    && crate::verification::resource_snapshot_valid(resource)
                    && resource.id == id.0
                    && crate::verification::same_resource_spec(
                        resource,
                        self.resources[resource_index as int],
                    )
                    && self.resources[resource_index as int].id == id.0
                    && crate::verification::resource_snapshot_valid(
                        self.resources[resource_index as int],
                    )
                    && resource_index < MAX_RESOURCES
                    && cursor as int
                        >= resource.range.start as int
                            + resource.initialized as int
                    && no_candidate_before(
                        self,
                        resource,
                        rounded,
                        align,
                        cursor as int,
                    )
                ),
                decreases (u64::MAX as int) - (cursor as int)
            )
        )]
        loop {
            let start = match cursor.checked_next_multiple_of(align) {
                Some(start) => start,
                None => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(0 < align as int);
                        crate::verification::lemma_next_multiple_props(
                            cursor as int,
                            align as int,
                        );
                        assert(cursor as int
                            <= vstd::std_specs::num::next_multiple_of(
                                cursor as int,
                                align as int,
                            ));
                        assert(vstd::std_specs::num::next_multiple_of(
                            cursor as int,
                            align as int,
                        ) > u64::MAX as int);
                        assert forall|candidate_start: int|
                            candidate_start_fits(
                                self,
                                resource,
                                rounded,
                                align,
                                candidate_start,
                            ) implies false by {
                            assert((cursor as int) <= candidate_start);
                            assert((candidate_start as int) <= u64::MAX as int);
                            assert(candidate_start % (align as int) == 0);
                            crate::verification::lemma_next_multiple_props(
                                cursor as int,
                                align as int,
                            );
                            assert(vstd::std_specs::num::next_multiple_of(
                                cursor as int,
                                align as int,
                            ) <= candidate_start);
                        }
                        assert(same_arena_state(old(self), self));
                        lemma_no_candidate_for_id(
                            self,
                            id.0,
                            resource,
                            resource_index as int,
                            rounded,
                            align,
                        );
                        lemma_any_candidate_same_arena(
                            old(self),
                            self,
                            id.0,
                            rounded,
                            align,
                        );
                        assert(!any_candidate_for_id(
                            old(self),
                            id.0,
                            rounded,
                            align,
                        ));
                        assert(!any_candidate_for_id(
                            self,
                            id.0,
                            rounded,
                            align,
                        ));
                        assert(id.0 != 0 && bytes != 0);
                        assert(crate::verification::is_power_of_two_u64(alignment));
                        assert(crate::verification::rounded_page_bytes(bytes) is Some);
                        assert(crate::verification::rounded_page_bytes(bytes)->0 == rounded);
                        assert(resource_present(self, id.0));
                        assert(arena_invariant(self));
                        reveal(allocate_contract);
                        assert(allocate_contract(
                            old(self),
                            self,
                            id,
                            bytes,
                            alignment,
                            Err(ResourceError::Capacity),
                        ));
                    }
                    return Err(ResourceError::Capacity);
                }
            };
            #[cfg(verus_only)]
            proof! {
                assert(0 < align as int);
                assert(start as int
                    == vstd::std_specs::num::next_multiple_of(
                        cursor as int,
                        align as int,
                    ));
                crate::verification::lemma_next_multiple_props(
                    cursor as int,
                    align as int,
                );
                assert((cursor as int) <= start as int);
                assert(start as int % (align as int) == 0);
            }
            let range = PhysicalRange::new(start, rounded);
            if !resource.range.contains(range) {
                #[cfg(verus_only)]
                proof! {
                    assert(!crate::verification::physical_range_contains(
                        resource.range,
                        range,
                    ));
                    assert forall|candidate_start: int|
                        candidate_start_fits(
                            self,
                            resource,
                            rounded,
                            align,
                            candidate_start,
                        ) implies false by {
                        assert((cursor as int) <= candidate_start);
                        assert((candidate_start as int) <= u64::MAX as int);
                        assert(candidate_start % (align as int) == 0);
                        crate::verification::lemma_next_multiple_props(
                            cursor as int,
                            align as int,
                        );
                        assert((start as int) <= candidate_start);
                        let candidate = PhysicalRange {
                            start: candidate_start as u64,
                            len: rounded,
                        };
                        assert(crate::verification::physical_range_contains(
                            resource.range,
                            candidate,
                        ));
                        assert(crate::verification::physical_range_valid(candidate));
                        assert(candidate_start as int + rounded as int
                            <= resource.range.start as int
                                + resource.range.len as int);
                        assert(start as int + rounded as int
                            <= resource.range.start as int
                                + resource.range.len as int);
                        assert((start as int) >= resource.range.start as int);
                        assert(start as int + rounded as int
                            <= u64::MAX as int);
                        assert(start != 0);
                        assert(rounded != 0);
                        assert(crate::verification::physical_range_valid(range));
                        assert(crate::verification::physical_range_contains(
                            resource.range,
                            range,
                        ));
                    }
                    lemma_no_candidate_for_id(
                        self,
                        id.0,
                        resource,
                        resource_index as int,
                        rounded,
                        align,
                    );
                    assert(same_arena_state(old(self), self));
                    lemma_any_candidate_same_arena(
                        old(self),
                        self,
                        id.0,
                        rounded,
                        align,
                    );
                    assert(!any_candidate_for_id(
                        self,
                        id.0,
                        rounded,
                        align,
                    ));
                    assert(!any_candidate_for_id(
                        old(self),
                        id.0,
                        rounded,
                        align,
                    ));
                    assert(arena_invariant(self));
                }
                return Err(ResourceError::Capacity);
            }
            #[cfg(verus_only)]
            proof! {
                assert(crate::verification::physical_range_contains(
                    resource.range,
                    range,
                ));
            }
            let mut blocker_index = MAX_ALLOCATIONS;
            let mut scan_slot = 0usize;
            #[cfg_attr(
                feature = "verus",
                verus_spec(
                    invariant (
                        scan_slot <= MAX_ALLOCATIONS
                        && arena_invariant(self)
                        && blocker_index <= MAX_ALLOCATIONS
                        && (blocker_index < MAX_ALLOCATIONS ==> {
                            &&& blocker_index < scan_slot as int
                            &&& crate::verification::physical_range_overlaps(
                                self.slots[blocker_index as int].allocation.range,
                                range,
                            )
                        })
                        && (blocker_index == MAX_ALLOCATIONS ==> forall|slot: int| #![auto]
                            0 <= slot < scan_slot as int
                                ==> !crate::verification::physical_range_overlaps(
                                    self.slots[slot].allocation.range,
                                    range,
                                ))
                    ),
                    decreases MAX_ALLOCATIONS - scan_slot
                )
            )]
            while scan_slot < MAX_ALLOCATIONS {
                if blocker_index == MAX_ALLOCATIONS
                    && self.slots[scan_slot].allocation.range.overlaps(range)
                {
                    blocker_index = scan_slot;
                }
                scan_slot += 1;
            }
            if blocker_index < MAX_ALLOCATIONS {
                let blocker_range = self.slots[blocker_index].allocation.range;
                #[cfg(verus_only)]
                proof! {
                    assert(crate::verification::physical_range_overlaps(
                        blocker_range,
                        range,
                    ));
                    assert(crate::verification::physical_range_valid(
                        blocker_range,
                    ));
                    assert(crate::verification::physical_range_valid(range));
                }
                let next_cursor = match blocker_range.end() {
                    Some(end) => end,
                    None => {
                        #[cfg(verus_only)]
                        proof! {
                            assert(false);
                        }
                        return Err(ResourceError::InvalidSnapshot);
                    }
                };
                #[cfg(verus_only)]
                proof! {
                    assert(next_cursor as int
                        == blocker_range.start as int + blocker_range.len as int);
                    assert(crate::verification::physical_range_overlaps(
                        blocker_range,
                        range,
                    ));
                    assert((start as int) < next_cursor as int);
                    assert((cursor as int) < next_cursor as int);
                    assert forall|candidate_start: int|
                        candidate_start_fits(
                            self,
                            resource,
                            rounded,
                            align,
                            candidate_start,
                        ) implies (next_cursor as int) <= candidate_start by {
                        assert((cursor as int) <= candidate_start);
                        assert(candidate_start % (align as int) == 0);
                        crate::verification::lemma_next_multiple_props(
                            cursor as int,
                            align as int,
                        );
                        assert((start as int) <= candidate_start);
                        if candidate_start < next_cursor as int {
                            let candidate = PhysicalRange {
                                start: candidate_start as u64,
                                len: rounded,
                            };
                            assert(crate::verification::physical_range_valid(candidate));
                            assert(crate::verification::physical_range_overlaps(
                                blocker_range,
                                candidate,
                            ));
                            assert(crate::verification::physical_range_overlaps(
                                self.slots[blocker_index as int].allocation.range,
                                candidate,
                            ));
                            assert(candidate_start_fits(
                                self,
                                resource,
                                rounded,
                                align,
                                candidate_start,
                            ));
                        }
                    }
                    assert(no_candidate_before(
                        self,
                        resource,
                        rounded,
                        align,
                        next_cursor as int,
                    ));
                }
                cursor = next_cursor;
            } else {
                #[cfg(verus_only)]
                proof! {
                    assert forall|slot: int| #![auto]
                        0 <= slot < MAX_ALLOCATIONS implies !crate::verification::physical_range_overlaps(
                            self.slots[slot].allocation.range,
                            range,
                        )
                    by {
                    }
                    assert(candidate_start_fits(
                        self,
                        resource,
                        rounded,
                        align,
                        start as int,
                    ));
                    assert forall|candidate_start: int|
                        candidate_start_fits(
                            self,
                            resource,
                            rounded,
                            align,
                            candidate_start,
                        ) implies (start as int) <= candidate_start by {
                        assert((cursor as int) <= candidate_start);
                        assert(candidate_start % (align as int) == 0);
                        crate::verification::lemma_next_multiple_props(
                            cursor as int,
                            align as int,
                        );
                    }
                    assert(any_candidate_for_id(
                        self,
                        id.0,
                        rounded,
                        align,
                    ));
                }
                #[cfg(verus_only)]
                proof! {
                    assert(same_arena_state(old(self), self));
                    lemma_candidate_fits_same_arena(
                        old(self),
                        self,
                        resource,
                        rounded,
                        align,
                        start as int,
                    );
                    assert(candidate_start_fits(
                        old(self),
                        resource,
                        rounded,
                        align,
                        start as int,
                    ));
                    assert forall|candidate_start: int|
                        candidate_start_fits(
                            old(self),
                            resource,
                            rounded,
                            align,
                            candidate_start,
                        ) implies (start as int) <= candidate_start by {
                        lemma_candidate_fits_same_arena(
                            old(self),
                            self,
                            resource,
                            rounded,
                            align,
                            candidate_start,
                        );
                        assert(candidate_start_fits(
                            self,
                            resource,
                            rounded,
                            align,
                            candidate_start,
                        ));
                        assert((cursor as int) <= candidate_start);
                        assert(candidate_start % (align as int) == 0);
                        crate::verification::lemma_next_multiple_props(
                            cursor as int,
                            align as int,
                        );
                    }
                }
                let allocation = AllocationSnapshot {
                    resource_id: id.0,
                    range,
                };
                #[cfg(verus_only)]
                proof! {
                    assert(crate::verification::physical_range_valid(range));
                    assert(start as int % (align as int) == 0);
                    assert(crate::verification::page_aligned_value(align));
                    assert(align as int == align as int * 1);
                    // start is a multiple of align, and align is a multiple of PAGE_SIZE.
                    assert(start as int
                        == (align as int) * ((start as int) / (align as int)))
                    by {
                        vstd::arithmetic::div_mod::lemma_fundamental_div_mod(
                            start as int,
                            align as int,
                        );
                    }
                    vstd::arithmetic::div_mod::lemma_mod_multiples_basic(
                        (start as int) / (align as int),
                        align as int,
                    );
                    assert(start as int % (super::PAGE_SIZE as int) == 0) by {
                        // align as int == PAGE_SIZE * k and start == align * q.
                        let k: int = (align as int) / (super::PAGE_SIZE as int);
                        let q: int = (start as int) / (align as int);
                        vstd::arithmetic::div_mod::lemma_fundamental_div_mod(
                            align as int,
                            super::PAGE_SIZE as int,
                        );
                        assert(align as int
                            == (super::PAGE_SIZE as int) * k);
                        assert(start as int
                            == (super::PAGE_SIZE as int) * (k * q))
                        by (nonlinear_arith)
                            requires
                                start as int == (align as int) * q,
                                align as int == (super::PAGE_SIZE as int) * k;
                        vstd::arithmetic::div_mod::lemma_mod_multiples_basic(
                            k * q,
                            super::PAGE_SIZE as int,
                        );
                    }
                    assert(crate::verification::page_aligned_value(start));
                    assert(crate::verification::page_aligned_value(rounded));
                    assert(crate::verification::allocation_layout_valid(
                        allocation,
                    ));
                    assert(crate::verification::same_resource_spec(
                        old(self).resources[resource_index as int],
                        resource,
                    ));
                    assert(crate::verification::resource_snapshot_valid(
                        old(self).resources[resource_index as int],
                    ));
                    assert(old(self).resources[resource_index as int].id == id.0);
                    assert(start as int
                        >= resource.range.start as int
                            + resource.initialized as int);
                    assert forall|r: int| #![auto]
                        0 <= r < MAX_RESOURCES
                            && crate::verification::resource_snapshot_valid(
                                old(self).resources[r],
                            )
                            implies crate::verification::resource_allows_allocation(
                                old(self).resources[r],
                                allocation,
                            )
                    by {
                        if r == resource_index as int {
                            assert(crate::verification::same_resource_spec(
                                old(self).resources[r],
                                resource,
                            ));
                            assert(old(self).resources[r].id
                                == allocation.resource_id);
                            assert(old(self).resources[r].range.start as int
                                + old(self).resources[r].initialized as int
                                <= u64::MAX as int);
                            assert(allocation.range.start as int
                                >= old(self).resources[r].range.start as int
                                    + old(self).resources[r].initialized as int);
                            assert(crate::verification::resource_allows_allocation(
                                old(self).resources[r],
                                allocation,
                            ));
                        } else {
                            assert(crate::verification::resource_snapshot_valid(
                                old(self).resources[resource_index as int],
                            ));
                            lemma_resource_pair_disjoint(
                                old(self).resources,
                                r,
                                resource_index as int,
                            );
                            assert(!crate::verification::physical_range_overlaps(
                                old(self).resources[r].range,
                                old(self).resources[resource_index as int].range,
                            ));
                            assert(!crate::verification::physical_range_overlaps(
                                old(self).resources[r].range,
                                allocation.range,
                            ));
                            assert(crate::verification::resource_allows_allocation(
                                old(self).resources[r],
                                allocation,
                            ));
                        }
                    }
                }
                match self.insert(allocation) {
                    Ok((index, generation)) => {
                        #[cfg(verus_only)]
                        proof! {
                            reveal(insert_contract);
                            reveal(allocate_contract);
                            assert(insert_contract(
                                old(self),
                                self,
                                allocation,
                                Ok((index, generation)),
                            ));
                            assert(index < MAX_ALLOCATIONS);
                            assert(crate::verification::allocation_empty(
                                old(self).slots[index as int].allocation,
                            ));
                            assert forall|i: int| #![auto]
                                0 <= i < index as int
                                implies !crate::verification::allocation_empty(
                                    old(self).slots[i].allocation,
                                )
                            by {
                            }
                            assert(self.generation as int
                                == old(self).generation as int + 1);
                            assert(generation == self.generation);
                            assert(resources_array_same(old(self), self));
                            assert forall|i: int| #![auto]
                                0 <= i < MAX_ALLOCATIONS && i != index as int
                                implies crate::verification::same_slot_spec(
                                    self.slots[i],
                                    old(self).slots[i],
                                )
                            by {
                            }
                            assert(crate::verification::same_allocation_spec(
                                self.slots[index as int].allocation,
                                allocation,
                            ));
                            assert(self.slots[index as int].generation
                                == self.generation);
                            assert(crate::verification::resource_snapshot_valid(
                                old(self).resources[resource_index as int],
                            ));
                            assert(old(self).resources[resource_index as int].id
                                == id.0);
                            assert(crate::verification::same_resource_spec(
                                old(self).resources[resource_index as int],
                                resource,
                            ));
                            assert(crate::verification::same_resource_spec(
                                resource,
                                old(self).resources[resource_index as int],
                            ));
                            assert(candidate_start_fits(
                                old(self),
                                resource,
                                rounded,
                                align,
                                start as int,
                            ));
                            lemma_candidate_fits_same_resource(
                                old(self),
                                resource,
                                old(self).resources[resource_index as int],
                                rounded,
                                align,
                                range.start as int,
                            );
                            assert(candidate_start_fits(
                                old(self),
                                old(self).resources[resource_index as int],
                                rounded,
                                align,
                                range.start as int,
                            ));
                            assert forall|start_candidate: int|
                                candidate_start_fits(
                                    old(self),
                                    old(self).resources[resource_index as int],
                                    rounded,
                                    align,
                                    start_candidate,
                                ) implies (range.start as int) <= start_candidate by {
                                lemma_candidate_fits_same_resource(
                                    old(self),
                                    resource,
                                    old(self).resources[resource_index as int],
                                    rounded,
                                    align,
                                    start_candidate,
                                );
                                assert(candidate_start_fits(
                                    old(self),
                                    resource,
                                    rounded,
                                    align,
                                    start_candidate,
                                ));
                            }
                            assert(range.start == start);
                            assert(range.len == rounded);
                            assert(allocate_contract(
                                old(self),
                                final(self),
                                id,
                                bytes,
                                alignment,
                                Ok((range, index, generation)),
                            ));
                        }
                        return Ok((range, index, generation));
                    }
                    Err(ResourceError::Capacity) => {
                        #[cfg(verus_only)]
                        proof! {
                            assert(allocate_contract(
                                old(self),
                                final(self),
                                id,
                                bytes,
                                alignment,
                                Err(ResourceError::Capacity),
                            ));
                        }
                        return Err(ResourceError::Capacity);
                    }
                    Err(error) => {
                        #[cfg(verus_only)]
                        proof! {
                            assert(false);
                        }
                        return Err(error);
                    }
                }
            }
        }
    }
}

#[cfg_attr(feature = "verus", verus_verify)]
impl BootResourceArena {
    /// Releases the reservation identified by its slot and generation.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                arena_invariant_pub(self),
            ensures
                #[verifier::proof_note("boot_resource_release")]
                release_contract(
                    old(self),
                    final(self),
                    index,
                    generation,
                    ret,
                )
        )
    )]
    pub fn release(&mut self, index: usize, generation: u64) -> Result<(), ResourceError> {
        #[cfg(verus_only)]
        proof! {
            lemma_arena_invariant_pub(self);
            assert(arena_invariant(self));
        }
        if index >= MAX_ALLOCATIONS {
            return Err(ResourceError::InvalidSnapshot);
        }
        if self.slots[index].generation != generation
            || self.slots[index].allocation.resource_id == 0
        {
            return Err(ResourceError::InvalidSnapshot);
        }
        self.slots[index].allocation = AllocationSnapshot {
            resource_id: 0,
            range: PhysicalRange::new(0, 0),
        };
        #[cfg(verus_only)]
        proof! {
            lemma_clear_slot_preserves_invariant(
                old(self),
                self,
                index as int,
            );
            assert(arena_invariant(self));
        }
        Ok(())
    }
}

#[cfg(feature = "verus")]
verus! {
pub open spec fn same_range_spec(a: PhysicalRange, b: PhysicalRange) -> bool {
    &&& a.start == b.start
    &&& a.len == b.len
}

pub(crate) open spec fn resources_array_same(
    a: &BootResourceArena,
    b: &BootResourceArena,
) -> bool {
    forall|i: int| #![auto]
        0 <= i < MAX_RESOURCES ==> crate::verification::same_resource_spec(
            a.resources[i],
            b.resources[i],
        )
}

pub(crate) open spec fn slots_array_same(
    a: &BootResourceArena,
    b: &BootResourceArena,
) -> bool {
    forall|i: int| #![auto]
        0 <= i < MAX_ALLOCATIONS ==> crate::verification::same_slot_spec(
            a.slots[i],
            b.slots[i],
        )
}

pub(crate) open spec fn same_arena_state(
    old_arena: &BootResourceArena,
    new_arena: &BootResourceArena,
) -> bool {
    &&& old_arena.generation == new_arena.generation
    &&& resources_array_same(old_arena, new_arena)
    &&& slots_array_same(old_arena, new_arena)
    &&& forall|i: int| #![auto]
        0 <= i < MAX_ALLOCATIONS ==> (
            old_arena.slots[i].allocation.range.start
                == new_arena.slots[i].allocation.range.start
            && old_arena.slots[i].allocation.range.len
                == new_arena.slots[i].allocation.range.len
            && old_arena.slots[i].allocation.resource_id
                == new_arena.slots[i].allocation.resource_id
            && old_arena.slots[i].generation == new_arena.slots[i].generation
        )
    &&& forall|i: int| #![auto]
        0 <= i < MAX_RESOURCES ==> (
            old_arena.resources[i].id == new_arena.resources[i].id
            && old_arena.resources[i].range.start
                == new_arena.resources[i].range.start
            && old_arena.resources[i].range.len
                == new_arena.resources[i].range.len
            && old_arena.resources[i].initialized
                == new_arena.resources[i].initialized
        )
}

pub(crate) proof fn lemma_candidate_fits_same_arena(
    a: &BootResourceArena,
    b: &BootResourceArena,
    resource: ResourceSnapshot,
    rounded: u64,
    alignment: u64,
    start: int,
)
    requires
        same_arena_state(a, b),
    ensures
        candidate_start_fits(a, resource, rounded, alignment, start)
            == candidate_start_fits(b, resource, rounded, alignment, start),
{
    assert forall|i: int| #![auto]
        0 <= i < MAX_ALLOCATIONS implies (
            a.slots[i].allocation.range.start
                == b.slots[i].allocation.range.start
            && a.slots[i].allocation.range.len
                == b.slots[i].allocation.range.len
        )
    by {
        assert(same_arena_state(a, b));
    }
}

pub(crate) open spec fn resources_well_formed(
    resources: [ResourceSnapshot; MAX_RESOURCES],
) -> bool {
    forall|i: int| #![auto]
        0 <= i < MAX_RESOURCES ==> {
            ||| crate::verification::resource_snapshot_empty(resources[i])
            ||| crate::verification::resource_snapshot_valid(resources[i])
        }
}

pub(crate) open spec fn resources_pairwise_disjoint(
    resources: [ResourceSnapshot; MAX_RESOURCES],
) -> bool {
    forall|i: int, j: int| #![trigger crate::verification::resource_snapshot_valid(resources[i]), crate::verification::resource_snapshot_valid(resources[j])]
        0 <= i < MAX_RESOURCES && 0 <= j < MAX_RESOURCES && i != j
            && crate::verification::resource_snapshot_valid(resources[i])
            && crate::verification::resource_snapshot_valid(resources[j])
            ==> resources[i].id != resources[j].id
                && !crate::verification::physical_range_overlaps(
                    resources[i].range,
                    resources[j].range,
                )
}

pub(crate) open spec fn slots_well_formed(slots: [Slot; MAX_ALLOCATIONS]) -> bool {
    forall|i: int| #![auto]
        0 <= i < MAX_ALLOCATIONS
            ==> crate::verification::allocation_empty(slots[i].allocation)
                || crate::verification::allocation_layout_valid(slots[i].allocation)
}

pub(crate) open spec fn slots_pairwise_disjoint(
    slots: [Slot; MAX_ALLOCATIONS],
) -> bool {
    forall|i: int, j: int| #![auto]
        0 <= i < MAX_ALLOCATIONS && 0 <= j < MAX_ALLOCATIONS && i != j
            && crate::verification::allocation_layout_valid(slots[i].allocation)
            && crate::verification::allocation_layout_valid(slots[j].allocation)
            ==> !crate::verification::physical_range_overlaps(
                slots[i].allocation.range,
                slots[j].allocation.range,
            )
}

pub(crate) open spec fn restore_resources_ready(
    next_resources: [ResourceSnapshot; MAX_RESOURCES],
    resources: Seq<ResourceSnapshot>,
) -> bool {
    &&& resources.len() <= MAX_RESOURCES
    &&& crate::verification::resources_slice_valid(resources)
    &&& crate::verification::resources_slice_unique_disjoint(resources)
    &&& forall|r: int|
        0 <= r < resources.len() ==> crate::verification::same_resource_spec(
            next_resources[r],
            resources[r],
        )
    &&& forall|r: int|
        resources.len() <= r < MAX_RESOURCES
            ==> crate::verification::resource_snapshot_empty(
                next_resources[r],
            )
}

pub(crate) open spec fn slots_generations_bounded(
    slots: [Slot; MAX_ALLOCATIONS],
    generation: u64,
) -> bool {
    forall|i: int| #![auto]
        0 <= i < MAX_ALLOCATIONS ==> slots[i].generation <= generation
}

pub(crate) open spec fn resources_empty_tail_prefix(
    resources: [ResourceSnapshot; MAX_RESOURCES],
) -> bool {
    forall|i: int, j: int| #![auto]
        0 <= i < j < MAX_RESOURCES
            && crate::verification::resource_snapshot_empty(resources[i])
            ==> crate::verification::resource_snapshot_empty(resources[j])
}

pub(crate) open spec fn slots_allowed_by_resources(
    resources: [ResourceSnapshot; MAX_RESOURCES],
    slots: [Slot; MAX_ALLOCATIONS],
) -> bool {
    forall|i: int, r: int| #![auto]
        0 <= i < MAX_ALLOCATIONS
            && 0 <= r < MAX_RESOURCES
            && crate::verification::allocation_layout_valid(slots[i].allocation)
            ==> crate::verification::resource_allows_allocation(
                resources[r],
                slots[i].allocation,
            )
}

#[verifier::inline]
pub(crate) open spec fn arena_parts_invariant(
    resources: [ResourceSnapshot; MAX_RESOURCES],
    slots: [Slot; MAX_ALLOCATIONS],
    generation: u64,
) -> bool {
    &&& resources_empty_tail_prefix(resources)
    &&& forall|i: int| #![auto]
        0 <= i < MAX_RESOURCES ==> {
            ||| crate::verification::resource_snapshot_empty(resources[i])
            ||| crate::verification::resource_snapshot_valid(resources[i])
        }
    &&& forall|i: int, j: int| #![trigger crate::verification::resource_snapshot_valid(resources[i]), crate::verification::resource_snapshot_valid(resources[j])]
        0 <= i < MAX_RESOURCES && 0 <= j < MAX_RESOURCES && i != j
            && crate::verification::resource_snapshot_valid(resources[i])
            && crate::verification::resource_snapshot_valid(resources[j])
            ==> resources[i].id != resources[j].id
                && !crate::verification::physical_range_overlaps(
                    resources[i].range,
                    resources[j].range,
                )
    &&& slots_allowed_by_resources(resources, slots)
    &&& forall|i: int| #![auto]
        0 <= i < MAX_ALLOCATIONS
            ==> crate::verification::allocation_empty(slots[i].allocation)
                || crate::verification::allocation_layout_valid(slots[i].allocation)
    &&& forall|i: int, j: int| #![auto]
        0 <= i < MAX_ALLOCATIONS && 0 <= j < MAX_ALLOCATIONS && i != j
            && crate::verification::allocation_layout_valid(slots[i].allocation)
            && crate::verification::allocation_layout_valid(slots[j].allocation)
            ==> !crate::verification::physical_range_overlaps(
                slots[i].allocation.range,
                slots[j].allocation.range,
            )
    &&& forall|i: int| #![auto]
        0 <= i < MAX_ALLOCATIONS ==> slots[i].generation <= generation
}

pub(crate) proof fn lemma_resource_pair_disjoint(
    resources: [ResourceSnapshot; MAX_RESOURCES],
    i: int,
    j: int,
)
    requires
        resources_pairwise_disjoint(resources),
        0 <= i < MAX_RESOURCES,
        0 <= j < MAX_RESOURCES,
        i != j,
        crate::verification::resource_snapshot_valid(resources[i]),
        crate::verification::resource_snapshot_valid(resources[j]),
    ensures
        crate::verification::resource_pair_disjoint(resources[i], resources[j]),
{
    assert(resources_pairwise_disjoint(resources));
    assert(crate::verification::resource_snapshot_valid(resources[i]));
    assert(crate::verification::resource_snapshot_valid(resources[j]));
    assert(resources[i].id != resources[j].id);
    assert(!crate::verification::physical_range_overlaps(
        resources[i].range,
        resources[j].range,
    ));
}

pub(crate) proof fn lemma_unique_valid_resource_id(
    arena: &BootResourceArena,
    id: u64,
    found_index: int,
)
    requires
        arena_invariant(arena),
        0 <= found_index < MAX_RESOURCES,
        crate::verification::resource_snapshot_valid(arena.resources[found_index]),
        arena.resources[found_index].id == id,
    ensures
        forall|i: int| #![auto]
            0 <= i < MAX_RESOURCES
                && crate::verification::resource_snapshot_valid(arena.resources[i])
                && arena.resources[i].id == id
            ==> i == found_index,
{
    assert(arena_invariant(arena));
    assert forall|i: int| #![auto]
        0 <= i < MAX_RESOURCES
            && crate::verification::resource_snapshot_valid(arena.resources[i])
            && arena.resources[i].id == id
        implies i == found_index by {
        if i != found_index {
            assert(crate::verification::resource_snapshot_valid(
                arena.resources[found_index],
            ));
            assert(arena.resources[i].id != arena.resources[found_index].id);
        }
    }
}

pub(crate) proof fn lemma_candidate_fits_same_resource(
    arena: &BootResourceArena,
    a: ResourceSnapshot,
    b: ResourceSnapshot,
    rounded: u64,
    alignment: u64,
    start: int,
)
    requires
        crate::verification::same_resource_spec(a, b),
    ensures
        candidate_start_fits(arena, a, rounded, alignment, start)
            == candidate_start_fits(arena, b, rounded, alignment, start),
{
}

pub(crate) proof fn lemma_any_candidate_same_arena(
    a: &BootResourceArena,
    b: &BootResourceArena,
    id: u64,
    rounded: u64,
    alignment: u64,
)
    requires
        same_arena_state(a, b),
    ensures
        any_candidate_for_id(a, id, rounded, alignment)
            == any_candidate_for_id(b, id, rounded, alignment),
{
    assert forall|i: int, start: int| #![auto]
        0 <= i < MAX_RESOURCES
            && crate::verification::resource_snapshot_valid(a.resources[i])
            && a.resources[i].id == id
            && candidate_start_fits(
                a,
                a.resources[i],
                rounded,
                alignment,
                start,
            )
        implies (
            0 <= i < MAX_RESOURCES
                && crate::verification::resource_snapshot_valid(b.resources[i])
                && b.resources[i].id == id
                && candidate_start_fits(
                    b,
                    b.resources[i],
                    rounded,
                    alignment,
                    start,
                )
        )
    by {
        assert(crate::verification::same_resource_spec(a.resources[i], b.resources[i]));
        lemma_candidate_fits_same_arena(
            a,
            b,
            a.resources[i],
            rounded,
            alignment,
            start,
        );
        lemma_candidate_fits_same_resource(
            b,
            a.resources[i],
            b.resources[i],
            rounded,
            alignment,
            start,
        );
    }
    assert forall|i: int, start: int| #![auto]
        0 <= i < MAX_RESOURCES
            && crate::verification::resource_snapshot_valid(b.resources[i])
            && b.resources[i].id == id
            && candidate_start_fits(
                b,
                b.resources[i],
                rounded,
                alignment,
                start,
            )
        implies (
            0 <= i < MAX_RESOURCES
                && crate::verification::resource_snapshot_valid(a.resources[i])
                && a.resources[i].id == id
                && candidate_start_fits(
                    a,
                    a.resources[i],
                    rounded,
                    alignment,
                    start,
                )
        )
    by {
        assert(crate::verification::same_resource_spec(a.resources[i], b.resources[i]));
        lemma_candidate_fits_same_arena(
            a,
            b,
            a.resources[i],
            rounded,
            alignment,
            start,
        );
        lemma_candidate_fits_same_resource(
            b,
            a.resources[i],
            b.resources[i],
            rounded,
            alignment,
            start,
        );
    }
}

pub(crate) proof fn lemma_no_candidate_for_id(
    arena: &BootResourceArena,
    id: u64,
    resource: ResourceSnapshot,
    found_index: int,
    rounded: u64,
    alignment: u64,
)
    requires
        arena_invariant(arena),
        0 <= found_index < MAX_RESOURCES,
        crate::verification::resource_snapshot_valid(
            arena.resources[found_index],
        ),
        arena.resources[found_index].id == id,
        crate::verification::same_resource_spec(
            resource,
            arena.resources[found_index],
        ),
        forall|start: int|
            candidate_start_fits(arena, resource, rounded, alignment, start)
                ==> false,
    ensures
        !any_candidate_for_id(arena, id, rounded, alignment),
{
    lemma_unique_valid_resource_id(arena, id, found_index);
    assert forall|i: int, start: int| #![auto]
        0 <= i < MAX_RESOURCES
            && crate::verification::resource_snapshot_valid(arena.resources[i])
            && arena.resources[i].id == id
            && candidate_start_fits(
                arena,
                arena.resources[i],
                rounded,
                alignment,
                start,
            )
        implies false
    by {
        assert(i == found_index);
        lemma_candidate_fits_same_resource(
            arena,
            resource,
            arena.resources[found_index],
            rounded,
            alignment,
            start,
        );
        assert(candidate_start_fits(
            arena,
            resource,
            rounded,
            alignment,
            start,
        ) == candidate_start_fits(
            arena,
            arena.resources[found_index],
            rounded,
            alignment,
            start,
        ));
    }
}

pub(crate) proof fn lemma_clear_slot_preserves_invariant(
    old_arena: &BootResourceArena,
    new_arena: &BootResourceArena,
    index: int,
)
    requires
        arena_invariant(old_arena),
        0 <= index < MAX_ALLOCATIONS,
        resources_array_same(old_arena, new_arena),
        old_arena.generation == new_arena.generation,
        crate::verification::allocation_empty(
            new_arena.slots[index].allocation,
        ),
        new_arena.slots[index].generation
            == old_arena.slots[index].generation,
        forall|j: int| #![auto]
            0 <= j < MAX_ALLOCATIONS && j != index
                ==> crate::verification::same_slot_spec(
                    new_arena.slots[j],
                    old_arena.slots[j],
                ),
    ensures
        arena_invariant(new_arena),
{
    assert(arena_invariant(old_arena));
    assert(resources_array_same(old_arena, new_arena));
    assert forall|i: int| #![auto]
        0 <= i < MAX_RESOURCES implies (
            crate::verification::resource_snapshot_empty(
                new_arena.resources[i],
            ) || crate::verification::resource_snapshot_valid(
                new_arena.resources[i],
            )
        )
    by {
        assert(crate::verification::same_resource_spec(
            old_arena.resources[i],
            new_arena.resources[i],
        ));
    }
    assert forall|i: int, j: int| #![trigger crate::verification::resource_snapshot_valid(new_arena.resources[i]), crate::verification::resource_snapshot_valid(new_arena.resources[j])]
        0 <= i < MAX_RESOURCES
            && 0 <= j < MAX_RESOURCES
            && i != j
            && crate::verification::resource_snapshot_valid(
                new_arena.resources[i],
            )
            && crate::verification::resource_snapshot_valid(
                new_arena.resources[j],
            )
        implies (
            new_arena.resources[i].id != new_arena.resources[j].id
            && !crate::verification::physical_range_overlaps(
                new_arena.resources[i].range,
                new_arena.resources[j].range,
            )
        )
    by {
        assert(crate::verification::same_resource_spec(
            old_arena.resources[i],
            new_arena.resources[i],
        ));
        assert(crate::verification::same_resource_spec(
            old_arena.resources[j],
            new_arena.resources[j],
        ));
        assert(crate::verification::resource_snapshot_valid(
            old_arena.resources[i],
        ));
        assert(crate::verification::resource_snapshot_valid(
            old_arena.resources[j],
        ));
        assert(old_arena.resources[i].id != old_arena.resources[j].id);
        assert(!crate::verification::physical_range_overlaps(
            old_arena.resources[i].range,
            old_arena.resources[j].range,
        ));
    }
    assert forall|i: int| #![auto]
        0 <= i < MAX_ALLOCATIONS implies (
            crate::verification::allocation_empty(
                new_arena.slots[i].allocation,
            ) || crate::verification::allocation_layout_valid(
                new_arena.slots[i].allocation,
            )
        )
    by {
        if i == index {
            assert(crate::verification::allocation_empty(
                new_arena.slots[i].allocation,
            ));
        } else {
            assert(crate::verification::same_slot_spec(
                new_arena.slots[i],
                old_arena.slots[i],
            ));
            assert(crate::verification::allocation_empty(
                old_arena.slots[i].allocation,
            ) || crate::verification::allocation_layout_valid(
                old_arena.slots[i].allocation,
            ));
        }
    }
    assert forall|i: int, j: int| #![auto]
        0 <= i < MAX_ALLOCATIONS
            && 0 <= j < MAX_ALLOCATIONS
            && i != j
            && crate::verification::allocation_layout_valid(
                new_arena.slots[i].allocation,
            )
            && crate::verification::allocation_layout_valid(
                new_arena.slots[j].allocation,
            )
        implies !crate::verification::physical_range_overlaps(
            new_arena.slots[i].allocation.range,
            new_arena.slots[j].allocation.range,
        )
    by {
        if i == index || j == index {
            assert(crate::verification::allocation_empty(
                new_arena.slots[index].allocation,
            ));
            assert(!crate::verification::allocation_layout_valid(
                new_arena.slots[index].allocation,
            ));
        } else {
            assert(crate::verification::same_slot_spec(
                new_arena.slots[i],
                old_arena.slots[i],
            ));
            assert(crate::verification::same_slot_spec(
                new_arena.slots[j],
                old_arena.slots[j],
            ));
            assert(crate::verification::allocation_layout_valid(
                old_arena.slots[i].allocation,
            ));
            assert(crate::verification::allocation_layout_valid(
                old_arena.slots[j].allocation,
            ));
            assert(!crate::verification::physical_range_overlaps(
                old_arena.slots[i].allocation.range,
                old_arena.slots[j].allocation.range,
            ));
        }
    }
    assert forall|i: int| #![auto]
        0 <= i < MAX_ALLOCATIONS
            implies new_arena.slots[i].generation <= new_arena.generation
    by {
        if i == index {
            assert(new_arena.slots[i].generation
                == old_arena.slots[i].generation);
        } else {
            assert(crate::verification::same_slot_spec(
                new_arena.slots[i],
                old_arena.slots[i],
            ));
        }
        assert(old_arena.slots[i].generation <= old_arena.generation);
    }
    assert(arena_invariant(old_arena));
    assert(resources_array_same(old_arena, new_arena));
    assert(resources_empty_tail_prefix(old_arena.resources));
    assert forall|i: int, j: int| #![auto]
        0 <= i < j < MAX_RESOURCES
            && crate::verification::resource_snapshot_empty(
                new_arena.resources[i],
            )
            implies crate::verification::resource_snapshot_empty(
                new_arena.resources[j],
            )
    by {
        assert(crate::verification::same_resource_spec(
            new_arena.resources[i],
            old_arena.resources[i],
        ));
        assert(crate::verification::same_resource_spec(
            new_arena.resources[j],
            old_arena.resources[j],
        ));
        assert(crate::verification::resource_snapshot_empty(
            old_arena.resources[i],
        ));
        assert(crate::verification::resource_snapshot_empty(
            old_arena.resources[j],
        ));
    }
    assert(slots_allowed_by_resources(
        old_arena.resources,
        old_arena.slots,
    ));
    assert forall|i: int, r: int| #![auto]
        0 <= i < MAX_ALLOCATIONS
            && 0 <= r < MAX_RESOURCES
            && crate::verification::allocation_layout_valid(
                new_arena.slots[i].allocation,
            )
            implies crate::verification::resource_allows_allocation(
                new_arena.resources[r],
                new_arena.slots[i].allocation,
            )
    by {
        assert(crate::verification::same_resource_spec(
            new_arena.resources[r],
            old_arena.resources[r],
        ));
        if i == index {
            assert(crate::verification::allocation_empty(
                new_arena.slots[i].allocation,
            ));
            assert(!crate::verification::allocation_layout_valid(
                new_arena.slots[i].allocation,
            ));
        } else {
            assert(crate::verification::same_slot_spec(
                new_arena.slots[i],
                old_arena.slots[i],
            ));
            assert(crate::verification::allocation_layout_valid(
                old_arena.slots[i].allocation,
            ));
            assert(crate::verification::resource_allows_allocation(
                old_arena.resources[r],
                old_arena.slots[i].allocation,
            ));
            assert(crate::verification::resource_allows_allocation(
                new_arena.resources[r],
                new_arena.slots[i].allocation,
            ));
        }
    }
    assert(slots_allowed_by_resources(
        new_arena.resources,
        new_arena.slots,
    ));
    assert(arena_invariant(new_arena));
}

#[verifier::inline]
pub(crate) open spec fn arena_invariant(arena: &BootResourceArena) -> bool {
    arena_parts_invariant(arena.resources, arena.slots, arena.generation)
}

pub closed spec fn arena_invariant_pub(arena: &BootResourceArena) -> bool {
    arena_invariant(arena)
}

pub(crate) proof fn lemma_arena_invariant_pub(arena: &BootResourceArena)
    requires
        arena_invariant_pub(arena),
    ensures
        arena_invariant(arena),
{
}

pub closed spec fn resources_contract(
    arena: &BootResourceArena,
    ret: &[ResourceSnapshot; MAX_RESOURCES],
) -> bool {
    forall|i: int| #![auto]
        0 <= i < MAX_RESOURCES ==> crate::verification::same_resource_spec(
            (*ret)[i],
            arena.resources[i],
        )
}

pub closed spec fn live_allocations_contract(
    arena: &BootResourceArena,
    ret: [AllocationSnapshot; MAX_ALLOCATIONS],
) -> bool {
    forall|i: int| #![auto]
        0 <= i < MAX_ALLOCATIONS ==> crate::verification::same_allocation_spec(
            ret[i],
            arena.slots[i].allocation,
        )
}

pub closed spec fn new_contract(arena: &BootResourceArena) -> bool {
    &&& arena.generation == 0
    &&& forall|i: int| #![auto]
        0 <= i < MAX_RESOURCES
        ==> crate::verification::resource_snapshot_empty(arena.resources[i])
    &&& forall|i: int| #![auto]
        0 <= i < MAX_ALLOCATIONS ==> {
            &&& crate::verification::allocation_empty(arena.slots[i].allocation)
            &&& arena.slots[i].generation == 0
        }
    &&& arena_invariant(arena)
}

pub(crate) open spec fn restore_resource_prefix(
    next_resources: [ResourceSnapshot; MAX_RESOURCES],
    next_slots: [Slot; MAX_ALLOCATIONS],
    next_generation: u64,
    resources: Seq<ResourceSnapshot>,
    live: Seq<AllocationSnapshot>,
    old_generation: u64,
    i: usize,
) -> bool {
    &&& i <= resources.len()
    &&& resources.len() <= MAX_RESOURCES
    &&& live.len() <= MAX_ALLOCATIONS
    &&& next_generation == old_generation
    &&& forall|k: int| #![auto]
        0 <= k < i ==> {
            &&& crate::verification::same_resource_spec(
                next_resources[k],
                resources[k],
            )
            &&& crate::verification::resource_snapshot_valid(
                resources[k],
            )
        }
    &&& forall|k: int, l: int| #![auto]
        0 <= k < l < i
            ==> crate::verification::resource_pair_disjoint(
                resources[k],
                resources[l],
            )
    &&& forall|k: int| #![auto]
        i <= k < MAX_RESOURCES ==> crate::verification::resource_snapshot_empty(
            next_resources[k],
        )
    &&& forall|k: int| #![auto]
        0 <= k < MAX_ALLOCATIONS ==> {
            &&& crate::verification::allocation_empty(
                next_slots[k].allocation,
            )
            &&& next_slots[k].generation == 0
        }
}

pub(crate) open spec fn restore_live_prefix(
    next_resources: [ResourceSnapshot; MAX_RESOURCES],
    next_slots: [Slot; MAX_ALLOCATIONS],
    next_generation: u64,
    resources: Seq<ResourceSnapshot>,
    live: Seq<AllocationSnapshot>,
    old_generation: u64,
    k: usize,
) -> bool {
    &&& k <= live.len()
    &&& resources.len() <= MAX_RESOURCES
    &&& live.len() <= MAX_ALLOCATIONS
    &&& crate::verification::resources_prefix_checked(
        resources,
        resources.len() as int,
    )
    &&& next_generation as int == old_generation as int + k as int
    &&& forall|r: int| #![auto]
        0 <= r < resources.len() ==> {
            &&& crate::verification::same_resource_spec(
                next_resources[r],
                resources[r],
            )
            &&& crate::verification::resource_snapshot_valid(
                resources[r],
            )
        }
    &&& forall|r: int, s: int| #![auto]
        0 <= r < s < resources.len()
            ==> crate::verification::resource_pair_disjoint(
                resources[r],
                resources[s],
            )
    &&& forall|r: int| #![auto]
        resources.len() <= r < MAX_RESOURCES
            ==> crate::verification::resource_snapshot_empty(
                next_resources[r],
            )
    &&& crate::verification::live_prefix_checked(resources, live, k as int)
    &&& forall|l: int| #![trigger next_slots[l]]
        0 <= l < k ==> {
            &&& crate::verification::same_allocation_spec(
                next_slots[l].allocation,
                live[l],
            )
            &&& next_slots[l].generation as int
                == old_generation as int + 1 + l
        }
    &&& forall|l: int| #![auto]
        k <= l < MAX_ALLOCATIONS ==> {
            &&& crate::verification::allocation_empty(
                next_slots[l].allocation,
            )
            &&& next_slots[l].generation == 0
        }
}

pub closed spec fn restore_contract(
    old_arena: &BootResourceArena,
    new_arena: &BootResourceArena,
    resources: Seq<ResourceSnapshot>,
    live: Seq<AllocationSnapshot>,
    result: Result<(), ResourceError>,
) -> bool {
    let acceptable = crate::verification::restore_inputs_acceptable(
        old_arena.generation,
        resources,
        live,
    );
    &&& match result {
        Ok(_) => {
            &&& arena_invariant(new_arena)
            &&& acceptable
            &&& new_arena.generation as int
                == old_arena.generation as int + live.len() as int
            &&& forall|i: int| #![auto]
                0 <= i < resources.len() ==> crate::verification::same_resource_spec(
                    new_arena.resources[i],
                    resources[i],
                )
            &&& forall|i: int| #![auto]
                resources.len() <= i < MAX_RESOURCES
                ==> crate::verification::resource_snapshot_empty(new_arena.resources[i])
            &&& forall|i: int| #![auto]
                0 <= i < live.len() ==> {
                    &&& crate::verification::same_allocation_spec(
                        new_arena.slots[i].allocation,
                        live[i],
                    )
                    &&& new_arena.slots[i].generation as int
                        == old_arena.generation as int + 1 + i
                }
            &&& forall|i: int| #![auto]
                live.len() <= i < MAX_ALLOCATIONS ==> {
                    &&& crate::verification::allocation_empty(
                        new_arena.slots[i].allocation,
                    )
                    &&& new_arena.slots[i].generation == 0
                }
        }
        Err(ResourceError::Capacity) => {
            &&& same_arena_state(old_arena, new_arena)
            &&& crate::verification::restore_capacity_error(
                old_arena.generation,
                resources,
                live,
            )
        }
        Err(ResourceError::InvalidSnapshot) => {
            &&& same_arena_state(old_arena, new_arena)
            &&& crate::verification::restore_invalid_snapshot_error(
                old_arena.generation,
                resources,
                live,
            )
        }
        Err(ResourceError::Overlap) => {
            &&& same_arena_state(old_arena, new_arena)
            &&& crate::verification::restore_overlap_error(
                old_arena.generation,
                resources,
                live,
            )
        }
        Err(_) => false,
    }
}

pub closed spec fn insert_contract(
    old_arena: &BootResourceArena,
    new_arena: &BootResourceArena,
    allocation: AllocationSnapshot,
    result: Result<(usize, u64), ResourceError>,
) -> bool {
    &&& arena_invariant(new_arena)
    &&& match result {
        Ok((index, generation)) => {
            &&& index < MAX_ALLOCATIONS
            &&& crate::verification::allocation_empty(old_arena.slots[index as int].allocation)
            &&& forall|i: int| #![auto]
                0 <= i < index as int
                ==> !crate::verification::allocation_empty(
                    old_arena.slots[i].allocation,
                )
            &&& forall|i: int| #![auto]
                0 <= i < MAX_ALLOCATIONS ==> !crate::verification::physical_range_overlaps(
                    old_arena.slots[i].allocation.range,
                    allocation.range,
                )
            &&& new_arena.generation as int == old_arena.generation as int + 1
            &&& generation == new_arena.generation
            &&& resources_array_same(old_arena, new_arena)
            &&& forall|i: int| #![auto]
                0 <= i < MAX_ALLOCATIONS && i != index as int
                ==> crate::verification::same_slot_spec(
                    new_arena.slots[i],
                    old_arena.slots[i],
                )
            &&& crate::verification::same_allocation_spec(
                new_arena.slots[index as int].allocation,
                allocation,
            )
            &&& new_arena.slots[index as int].generation == new_arena.generation
        }
        Err(ResourceError::Overlap) => {
            &&& exists|i: int|
                0 <= i < MAX_ALLOCATIONS && crate::verification::physical_range_overlaps(
                    old_arena.slots[i].allocation.range,
                    allocation.range,
                )
            &&& same_arena_state(old_arena, new_arena)
        }
        Err(ResourceError::Capacity) => {
            &&& forall|i: int| #![auto]
                0 <= i < MAX_ALLOCATIONS ==> !crate::verification::physical_range_overlaps(
                    old_arena.slots[i].allocation.range,
                    allocation.range,
                )
            &&& (
                forall|i: int| #![auto]
                    0 <= i < MAX_ALLOCATIONS
                    ==> !crate::verification::allocation_empty(
                        old_arena.slots[i].allocation,
                    )
                || old_arena.generation == u64::MAX
            )
            &&& same_arena_state(old_arena, new_arena)
        }
        Err(_) => false,
    }
}

pub(crate) open spec fn candidate_start_fits(
    arena: &BootResourceArena,
    resource: ResourceSnapshot,
    rounded: u64,
    alignment: u64,
    start: int,
) -> bool {
    let candidate = PhysicalRange {
        start: start as u64,
        len: rounded,
    };
    &&& 0 <= start <= u64::MAX as int
    &&& start
        >= resource.range.start as int + resource.initialized as int
    &&& start % (alignment as int) == 0
    &&& crate::verification::physical_range_contains(resource.range, candidate)
    &&& forall|i: int| #![auto]
        0 <= i < MAX_ALLOCATIONS ==> !crate::verification::physical_range_overlaps(
            arena.slots[i].allocation.range,
            candidate,
        )
}

pub(crate) open spec fn resource_present(arena: &BootResourceArena, id: u64) -> bool {
    exists|i: int|
        0 <= i < MAX_RESOURCES
            && crate::verification::resource_snapshot_valid(arena.resources[i])
            && arena.resources[i].id == id
}

pub(crate) open spec fn any_candidate(
    arena: &BootResourceArena,
    rounded: u64,
    alignment: u64,
) -> bool {
    exists|i: int, start: int|
        0 <= i < MAX_RESOURCES
            && crate::verification::resource_snapshot_valid(arena.resources[i])
            && candidate_start_fits(
                arena,
                arena.resources[i],
                rounded,
                alignment,
                start,
            )
}

pub(crate) open spec fn any_candidate_for_id(
    arena: &BootResourceArena,
    id: u64,
    rounded: u64,
    alignment: u64,
) -> bool {
    exists|i: int, start: int|
        0 <= i < MAX_RESOURCES
            && crate::verification::resource_snapshot_valid(arena.resources[i])
            && arena.resources[i].id == id
            && candidate_start_fits(
                arena,
                arena.resources[i],
                rounded,
                alignment,
                start,
            )
}

pub(crate) open spec fn no_candidate_before(
    arena: &BootResourceArena,
    resource: ResourceSnapshot,
    rounded: u64,
    alignment: u64,
    cursor: int,
) -> bool {
    forall|start: int|
        candidate_start_fits(arena, resource, rounded, alignment, start)
            ==> cursor <= start
}

pub(crate) open spec fn any_candidate_for_resource(
    arena: &BootResourceArena,
    resource: ResourceSnapshot,
    rounded: u64,
    alignment: u64,
) -> bool {
    exists|start: int|
        candidate_start_fits(arena, resource, rounded, alignment, start)
}

pub closed spec fn allocate_contract(
    old_arena: &BootResourceArena,
    new_arena: &BootResourceArena,
    id: ResourceId,
    bytes: u64,
    alignment: u64,
    result: Result<(PhysicalRange, usize, u64), ResourceError>,
) -> bool {
    let invalid = id.0 == 0 || bytes == 0
        || !crate::verification::is_power_of_two_u64(alignment);
    let rounded_opt = crate::verification::rounded_page_bytes(bytes);
    let align = crate::verification::alignment_for(alignment);
    &&& arena_invariant(new_arena)
    &&& match result {
        Err(ResourceError::InvalidRequest) => {
            &&& invalid
            &&& same_arena_state(old_arena, new_arena)
        }
        Err(ResourceError::Unavailable) => {
            &&& !invalid
            &&& rounded_opt is Some
            &&& !resource_present(old_arena, id.0)
            &&& same_arena_state(old_arena, new_arena)
        }
        Err(ResourceError::Capacity) => {
            &&& !invalid
            &&& same_arena_state(old_arena, new_arena)
            &&& (
                rounded_opt is None
                || {
                    resource_present(new_arena, id.0)
                    && {
                        let rounded = rounded_opt->0;
                        let any = any_candidate_for_id(
                            new_arena,
                            id.0,
                            rounded,
                            align,
                        );
                        !any || (any && (
                            forall|i: int| #![auto]
                                0 <= i < MAX_ALLOCATIONS
                                ==> !crate::verification::allocation_empty(
                                    new_arena.slots[i].allocation,
                                )
                            || new_arena.generation == u64::MAX
                        ))
                    }
                }
            )
        }
        Ok((range, index, generation)) => {
            let rounded = rounded_opt->0;
            &&& !invalid
            &&& rounded_opt is Some
            &&& resource_present(old_arena, id.0)
            &&& exists|i: int|
                0 <= i < MAX_RESOURCES
                    && crate::verification::resource_snapshot_valid(
                        old_arena.resources[i],
                    )
                    && old_arena.resources[i].id == id.0
                    && {
                        let resource = old_arena.resources[i];
                        &&& candidate_start_fits(
                            old_arena,
                            resource,
                            rounded,
                            align,
                            range.start as int,
                        )
                        &&& forall|start: int|
                            candidate_start_fits(
                                old_arena,
                                resource,
                                rounded,
                                align,
                                start,
                            ) ==> range.start as int <= start
                    }
            &&& range.len == rounded
            &&& index < MAX_ALLOCATIONS
            &&& crate::verification::allocation_empty(
                old_arena.slots[index as int].allocation,
            )
            &&& forall|i: int| #![auto]
                0 <= i < index as int
                ==> !crate::verification::allocation_empty(
                    old_arena.slots[i].allocation,
                )
            &&& forall|i: int| #![auto]
                0 <= i < MAX_ALLOCATIONS
                ==> !crate::verification::physical_range_overlaps(
                    old_arena.slots[i].allocation.range,
                    range,
                )
            &&& new_arena.generation as int
                == old_arena.generation as int + 1
            &&& generation == new_arena.generation
            &&& resources_array_same(old_arena, new_arena)
            &&& forall|i: int| #![auto]
                0 <= i < MAX_ALLOCATIONS && i != index as int
                ==> crate::verification::same_slot_spec(
                    new_arena.slots[i],
                    old_arena.slots[i],
                )
            &&& new_arena.slots[index as int].allocation.resource_id == id.0
            &&& same_range_spec(new_arena.slots[index as int].allocation.range, range)
            &&& new_arena.slots[index as int].generation == new_arena.generation
        }
        Err(_) => false,
    }
}

pub open spec fn option_same_range_spec(
    option: Option<PhysicalRange>,
    range: PhysicalRange,
) -> bool {
    match option {
        Some(actual) => same_range_spec(actual, range),
        None => false,
    }
}

pub open spec fn resource_overlaps_live_range(
    resource: ResourceSnapshot,
    slot_id: u64,
    range: PhysicalRange,
) -> bool {
    crate::verification::resource_snapshot_valid(resource)
        && resource.id == slot_id
        && crate::verification::physical_range_overlaps(resource.range, range)
}

pub closed spec fn transferred_slot_contract(
    arena: &BootResourceArena,
    range: PhysicalRange,
    result: Result<usize, ResourceError>,
) -> bool {
    match result {
        Ok(index) => {
            &&& 0 <= index < MAX_ALLOCATIONS
            &&& crate::verification::allocation_layout_valid(
                arena.slots[index as int].allocation,
            )
            &&& same_range_spec(
                arena.slots[index as int].allocation.range,
                range,
            )
        }
        Err(ResourceError::InvalidSnapshot) => {
            forall|i: int| #![auto]
                0 <= i < MAX_ALLOCATIONS ==> !(
                    crate::verification::allocation_layout_valid(
                        arena.slots[i].allocation,
                    ) && same_range_spec(
                        arena.slots[i].allocation.range,
                        range,
                    )
                )
        }
        Err(_) => false,
    }
}

pub closed spec fn transferable_tail_contract(
    arena: &BootResourceArena,
    range: PhysicalRange,
    result: Result<Option<PhysicalRange>, ResourceError>,
) -> bool {
    match result {
        Ok(tail) => {
            exists|slot: int| #![trigger same_range_spec(
                arena.slots[slot].allocation.range,
                range,
            )]
                0 <= slot < MAX_ALLOCATIONS
                    && crate::verification::allocation_layout_valid(
                        arena.slots[slot].allocation,
                    )
                    && same_range_spec(
                        arena.slots[slot].allocation.range,
                        range,
                    )
                    && {
                        let slot_id = arena.slots[slot].allocation.resource_id;
                        if exists|r: int| 0 <= r < MAX_RESOURCES
                            && resource_overlaps_live_range(
                                arena.resources[r],
                                slot_id,
                                range,
                            ) {
                            exists|r: int| #![trigger crate::verification::transferable_tail_matches_resource(
                                arena.resources[r],
                                range,
                                tail,
                            )]
                                0 <= r < MAX_RESOURCES
                                    && resource_overlaps_live_range(
                                        arena.resources[r],
                                        slot_id,
                                        range,
                                    )
                                    && crate::verification::transferable_tail_matches_resource(
                                        arena.resources[r],
                                        range,
                                        tail,
                                    )
                        } else {
                            option_same_range_spec(tail, range)
                        }
                    }
        }
        Err(ResourceError::InvalidSnapshot) => {
            forall|i: int| #![auto]
                0 <= i < MAX_ALLOCATIONS ==> !(
                    crate::verification::allocation_layout_valid(
                        arena.slots[i].allocation,
                    ) && same_range_spec(
                        arena.slots[i].allocation.range,
                        range,
                    )
                )
        }
        Err(_) => false,
    }
}

pub closed spec fn retire_contract(
    old_arena: &BootResourceArena,
    new_arena: &BootResourceArena,
    range: PhysicalRange,
    result: Result<(), ResourceError>,
) -> bool {
    &&& arena_invariant(new_arena)
    &&& old_arena.generation == new_arena.generation
    &&& resources_array_same(old_arena, new_arena)
    &&& match result {
        Ok(()) => {
            exists|i: int| #![auto]
                0 <= i < MAX_ALLOCATIONS
                    && crate::verification::allocation_layout_valid(
                        old_arena.slots[i].allocation,
                    )
                    && same_range_spec(
                        old_arena.slots[i].allocation.range,
                        range,
                    )
                    && crate::verification::allocation_empty(
                        new_arena.slots[i].allocation,
                    )
                    && new_arena.slots[i].generation
                        == old_arena.slots[i].generation
                    && forall|j: int| #![auto]
                        0 <= j < MAX_ALLOCATIONS && j != i
                        ==> crate::verification::same_slot_spec(
                            new_arena.slots[j],
                            old_arena.slots[j],
                        )
        }
        Err(ResourceError::InvalidSnapshot) => {
            &&& slots_array_same(old_arena, new_arena)
            &&& forall|i: int| #![auto]
                0 <= i < MAX_ALLOCATIONS ==> !(
                    crate::verification::allocation_layout_valid(
                        old_arena.slots[i].allocation,
                    ) && same_range_spec(
                        old_arena.slots[i].allocation.range,
                        range,
                    )
                )
        }
        Err(_) => false,
    }
}

/// Postcondition for [`BootResourceArena::release`].
pub closed spec fn release_contract(
    old_arena: &BootResourceArena,
    new_arena: &BootResourceArena,
    index: usize,
    generation: u64,
    result: Result<(), ResourceError>,
) -> bool {
    &&& arena_invariant(new_arena)
    &&& new_arena.generation == old_arena.generation
    &&& resources_array_same(old_arena, new_arena)
    &&& match result {
        Ok(_) => {
            &&& index < MAX_ALLOCATIONS
            &&& old_arena.slots[index as int].generation == generation
            &&& old_arena.slots[index as int].allocation.resource_id != 0
            &&& crate::verification::allocation_default(
                new_arena.slots[index as int].allocation,
            )
            &&& new_arena.slots[index as int].generation
                == old_arena.slots[index as int].generation
            &&& forall|i: int| #![auto]
                0 <= i < MAX_ALLOCATIONS && i != index as int
                ==> crate::verification::same_slot_spec(
                    new_arena.slots[i],
                    old_arena.slots[i],
                )
        }
        Err(ResourceError::InvalidSnapshot) => {
            &&& (if index < MAX_ALLOCATIONS {
                old_arena.slots[index as int].generation != generation
                    || old_arena.slots[index as int].allocation.resource_id == 0
            } else {
                true
            })
            &&& slots_array_same(old_arena, new_arena)
        }
        Err(_) => false,
    }
}
}

impl BootResourceArena {
    /// Returns the pages outside retained arena capacity without releasing the
    /// live allocation. `None` means the entire allocation stays in the arena.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                arena_invariant_pub(self),
            ensures
                #[verifier::proof_note("boot_resource_transferable_tail")]
                transferable_tail_contract(self, range, ret)
        )
    )]
    pub fn transferable_tail(
        &self,
        range: PhysicalRange,
    ) -> Result<Option<PhysicalRange>, ResourceError> {
        #[cfg(verus_only)]
        proof! {
            lemma_arena_invariant_pub(self);
            assert(arena_invariant(self));
        }
        let slot = match self.transferred_slot(range) {
            Ok(slot) => slot,
            Err(error) => {
                #[cfg(verus_only)]
                proof! {
                    assert(error == ResourceError::InvalidSnapshot);
                    assert(transferred_slot_contract(self, range, Err(error)));
                    assert(transferable_tail_contract(self, range, Err(error)));
                }
                return Err(error);
            }
        };
        let id = self.slots[slot].allocation.resource_id;
        #[cfg(verus_only)]
        proof! {
            assert(transferred_slot_contract(self, range, Ok(slot)));
            assert(crate::verification::allocation_layout_valid(
                self.slots[slot as int].allocation,
            ));
            assert(id != 0);
            assert(same_range_spec(
                self.slots[slot as int].allocation.range,
                range,
            ));
            assert(crate::verification::physical_range_valid(range));
            assert(crate::verification::physical_range_end(range) is Some);
        }
        let mut found_resource = false;
        let mut resource_index = 0usize;
        let mut scan_resource = 0usize;
        #[cfg_attr(
            feature = "verus",
            verus_spec(
                invariant (
                    scan_resource <= MAX_RESOURCES
                    && arena_invariant(self)
                    && resource_index < MAX_RESOURCES
                    && id != 0
                    && (found_resource ==> {
                        &&& resource_index < scan_resource as int
                        &&& crate::verification::resource_snapshot_valid(
                            self.resources[resource_index as int],
                        )
                        &&& self.resources[resource_index as int].id == id
                        &&& crate::verification::physical_range_overlaps(
                            self.resources[resource_index as int].range,
                            range,
                        )
                    })
                    && (!found_resource ==> forall|j: int| #![auto]
                        0 <= j < scan_resource as int
                            ==> !resource_overlaps_live_range(
                                self.resources[j],
                                id,
                                range,
                            ))
                ),
                decreases MAX_RESOURCES - scan_resource
            )
        )]
        while scan_resource < MAX_RESOURCES {
            let current = scan_resource;
            let resource = self.resources[current];
            let matches = resource.id == id && resource.range.overlaps(range);
            if !found_resource && matches {
                resource_index = current;
                found_resource = true;
            }
            scan_resource = current + 1;
            #[cfg(verus_only)]
            proof! {
                if found_resource {
                    if resource_index == current {
                        assert(resource_index == scan_resource as int - 1);
                        assert(matches);
                        assert(resource.id == id);
                        assert(crate::verification::physical_range_overlaps(
                            resource.range,
                            range,
                        ));
                        assert(self.resources[resource_index as int].id == id);
                        assert(crate::verification::physical_range_overlaps(
                            self.resources[resource_index as int].range,
                            range,
                        ));
                    } else {
                        assert(resource_index < current as int);
                        assert(self.resources[resource_index as int].id == id);
                        assert(crate::verification::physical_range_overlaps(
                            self.resources[resource_index as int].range,
                            range,
                        ));
                    }
                    assert(resource_index < scan_resource as int);
                    assert(crate::verification::resource_snapshot_valid(
                        self.resources[resource_index as int],
                    ) || crate::verification::resource_snapshot_empty(
                        self.resources[resource_index as int],
                    ));
                    assert(id != 0);
                    assert(!crate::verification::resource_snapshot_empty(
                        self.resources[resource_index as int],
                    ));
                    assert(crate::verification::resource_snapshot_valid(
                        self.resources[resource_index as int],
                    ));
                } else {
                    assert forall|j: int| #![auto]
                        0 <= j < scan_resource as int
                            ==> !resource_overlaps_live_range(
                                self.resources[j],
                                id,
                                range,
                            )
                    by {
                        if j == current as int {
                            assert(!matches);
                            assert(
                                self.resources[j].id != id
                                    || !crate::verification::physical_range_overlaps(
                                        self.resources[j].range,
                                        range,
                                    )
                            );
                        }
                    }
                }
            }
        }
        let start = if found_resource {
            let resource_range = self.resources[resource_index].range;
            #[cfg(verus_only)]
            proof! {
                assert(crate::verification::resource_snapshot_valid(
                    self.resources[resource_index as int],
                ));
                assert(crate::verification::physical_range_valid(resource_range));
                assert(crate::verification::physical_range_end(resource_range) is Some);
            }
            match resource_range.end() {
                Some(end) => end,
                None => {
                    #[cfg(verus_only)]
                    proof! {
                        assert(false);
                    }
                    return Err(ResourceError::InvalidSnapshot);
                }
            }
        } else {
            range.start
        };
        let end = match range.end() {
            Some(end) => end,
            None => {
                #[cfg(verus_only)]
                proof! {
                    assert(false);
                }
                return Err(ResourceError::InvalidSnapshot);
            }
        };
        let tail = if start < end {
            Some(PhysicalRange::new(start, end - start))
        } else {
            None
        };
        #[cfg(verus_only)]
        proof! {
            if found_resource {
                assert(resource_overlaps_live_range(
                    self.resources[resource_index as int],
                    id,
                    range,
                ));
                let resource_end = self.resources[resource_index as int].range.start as int
                    + self.resources[resource_index as int].range.len as int;
                let range_end = range.start as int + range.len as int;
                assert(resource_end <= u64::MAX as int);
                assert(range_end <= u64::MAX as int);
                if resource_end < range_end {
                    assert(start == resource_end as u64);
                    assert(end == range_end as u64);
                    assert(tail is Some);
                    assert(tail->0.start == resource_end as u64);
                    assert(tail->0.len == (range_end - resource_end) as u64);
                } else {
                    assert(tail is None);
                }
                assert(crate::verification::transferable_tail_matches_resource(
                    self.resources[resource_index as int],
                    range,
                    tail,
                ));
                assert(transferable_tail_contract(self, range, Ok(tail)));
            } else {
                assert forall|r: int| #![auto]
                    0 <= r < MAX_RESOURCES
                        ==> !resource_overlaps_live_range(
                            self.resources[r],
                            id,
                            range,
                        )
                by {
                }
                assert(start == range.start);
                assert(crate::verification::physical_range_end_contract(
                    range,
                    Some(end),
                ));
                assert(crate::verification::physical_range_end(range) == Some(end));
                assert(end as int == range.start as int + range.len as int);
                assert(start < end);
                assert(tail is Some);
                assert(same_range_spec(tail->0, range));
                assert(option_same_range_spec(tail, range));
                assert(transferable_tail_contract(self, range, Ok(tail)));
            }
        }
        Ok(tail)
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                arena_invariant_pub(self),
            ensures
                transferred_slot_contract(self, range, ret)
        )
    )]
    fn transferred_slot(&self, range: PhysicalRange) -> Result<usize, ResourceError> {
        #[cfg(verus_only)]
        proof! {
            lemma_arena_invariant_pub(self);
            assert(arena_invariant(self));
        }
        let mut i = 0usize;
        #[cfg_attr(
            feature = "verus",
            verus_spec(
                invariant (
                    i <= MAX_ALLOCATIONS
                    && arena_invariant(self)
                    && forall|j: int| #![auto]
                        0 <= j < i as int ==> !(
                            crate::verification::allocation_layout_valid(
                                self.slots[j].allocation,
                            )
                                && same_range_spec(
                                    self.slots[j].allocation.range,
                                    range,
                                )
                        )
                ),
                decreases MAX_ALLOCATIONS - i
            )
        )]
        while i < MAX_ALLOCATIONS {
            let matches = self.slots[i].allocation.resource_id != 0
                && self.slots[i].allocation.range.start == range.start
                && self.slots[i].allocation.range.len == range.len;
            if matches {
                #[cfg(verus_only)]
                proof! {
                    assert(!crate::verification::allocation_empty(
                        self.slots[i as int].allocation,
                    ));
                    assert(crate::verification::allocation_layout_valid(
                        self.slots[i as int].allocation,
                    ));
                    assert(same_range_spec(
                        self.slots[i as int].allocation.range,
                        range,
                    ));
                    assert(transferred_slot_contract(
                        self,
                        range,
                        Ok(i),
                    ));
                }
                return Ok(i);
            }
            i += 1;
            #[cfg(verus_only)]
            proof! {
                assert forall|j: int| #![auto]
                    0 <= j < i as int ==> !(
                        crate::verification::allocation_layout_valid(
                            self.slots[j].allocation,
                        ) && same_range_spec(
                            self.slots[j].allocation.range,
                            range,
                        )
                    )
                by {
                    if j == i as int - 1 {
                        assert(!matches);
                        assert(
                            self.slots[j].allocation.resource_id == 0
                                || self.slots[j].allocation.range.start != range.start
                                || self.slots[j].allocation.range.len != range.len
                        );
                        if crate::verification::allocation_layout_valid(
                            self.slots[j].allocation,
                        ) {
                            assert(self.slots[j].allocation.resource_id != 0);
                            assert(
                                self.slots[j].allocation.range.start != range.start
                                    || self.slots[j].allocation.range.len != range.len
                            );
                            assert(!same_range_spec(
                                self.slots[j].allocation.range,
                                range,
                            ));
                        }
                    }
                }
            }
        }
        #[cfg(verus_only)]
        proof! {
            assert(forall|j: int| #![auto]
                0 <= j < MAX_ALLOCATIONS ==> !(
                    crate::verification::allocation_layout_valid(
                        self.slots[j].allocation,
                    ) && same_range_spec(
                        self.slots[j].allocation.range,
                        range,
                    )
                ));
            assert(transferred_slot_contract(
                self,
                range,
                Err(ResourceError::InvalidSnapshot),
            ));
        }
        Err(ResourceError::InvalidSnapshot)
    }

    /// Retires the original reservation, including any retained prefix.
    ///
    /// # Safety
    /// The caller must be the unique owner of this inherited allocation, with
    /// no remaining archive borrows. Any pages outside the arena must already
    /// have transferred to their new owner.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                arena_invariant_pub(self),
            ensures
                #[verifier::proof_note("boot_resource_retire")]
                retire_contract(old(self), final(self), range, ret)
        )
    )]
    pub unsafe fn retire_transferred(&mut self, range: PhysicalRange) -> Result<(), ResourceError> {
        #[cfg(verus_only)]
        proof! {
            lemma_arena_invariant_pub(self);
            assert(arena_invariant(self));
        }
        let slot = match self.transferred_slot(range) {
            Ok(slot) => slot,
            Err(error) => {
                #[cfg(verus_only)]
                proof! {
                    assert(error == ResourceError::InvalidSnapshot);
                    assert(transferred_slot_contract(self, range, Err(error)));
                    assert(same_arena_state(old(self), self));
                    assert(slots_array_same(old(self), self));
                    reveal(retire_contract);
                    assert(retire_contract(
                        old(self),
                        final(self),
                        range,
                        Err(error),
                    ));
                }
                return Err(error);
            }
        };
        #[cfg(verus_only)]
        proof! {
            assert(transferred_slot_contract(self, range, Ok(slot)));
            assert(slot < MAX_ALLOCATIONS);
            assert(crate::verification::allocation_layout_valid(
                self.slots[slot as int].allocation,
            ));
            assert(same_range_spec(
                self.slots[slot as int].allocation.range,
                range,
            ));
            assert(same_arena_state(old(self), self));
        }
        let generation = self.slots[slot].generation;
        let result = self.release(slot, generation);
        #[cfg(verus_only)]
        proof! {
            reveal(release_contract);
            assert(release_contract(
                old(self),
                self,
                slot,
                generation,
                result,
            ));
            assert(result is Ok);
            assert(crate::verification::allocation_empty(
                self.slots[slot as int].allocation,
            ));
            assert(self.slots[slot as int].generation
                == old(self).slots[slot as int].generation);
            assert forall|j: int| #![auto]
                0 <= j < MAX_ALLOCATIONS && j != slot as int
                implies crate::verification::same_slot_spec(
                    self.slots[j],
                    old(self).slots[j],
                )
            by {
            }
            reveal(retire_contract);
            assert(retire_contract(
                old(self),
                final(self),
                range,
                result,
            ));
        }
        result
    }

    /// Returns the resource reservations transferred into this arena.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => ensures
                #[verifier::proof_note("boot_resource_resources")]
                resources_contract(self, ret)
        )
    )]
    pub fn resources(&self) -> &[ResourceSnapshot; MAX_RESOURCES] {
        &self.resources
    }

    /// Returns all live allocations, including inherited allocations.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => ensures
                #[verifier::proof_note("boot_resource_live_allocations")]
                live_allocations_contract(self, ret)
        )
    )]
    pub fn live_allocations(&self) -> [AllocationSnapshot; MAX_ALLOCATIONS] {
        let mut result = [AllocationSnapshot {
            resource_id: 0,
            range: PhysicalRange::new(0, 0),
        }; MAX_ALLOCATIONS];
        let mut i = 0usize;
        #[cfg_attr(
            feature = "verus",
            verus_spec(
                invariant (
                    i <= MAX_ALLOCATIONS
                    && forall|j: int| #![auto]
                        0 <= j < i as int ==> crate::verification::same_allocation_spec(
                            result[j],
                            self.slots[j].allocation,
                        )
                ),
                decreases MAX_ALLOCATIONS - i
            )
        )]
        while i < MAX_ALLOCATIONS {
            result[i] = self.slots[i].allocation;
            i += 1;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ownership_reuses_holes_retires_dead_stages_and_rejects_stale_releases() {
        let resource = ResourceSnapshot {
            id: 1,
            range: PhysicalRange::new(4096, 256 * 4096),
            initialized: 3,
        };
        let mut arenas = BootResourceArena::new();
        arenas.restore(&[resource], &[]).unwrap();
        let (a, ai, ag) = arenas.allocate(ResourceId(1), 4096, 4096).unwrap();
        let (b, ..) = arenas.allocate(ResourceId(1), 4096, 4096).unwrap();
        arenas.release(ai, ag).unwrap();
        let (c, ci, cg) = arenas.allocate(ResourceId(1), 4096, 4096).unwrap();
        assert_eq!(a, c);
        assert!(arenas.release(ai, ag).is_err());
        arenas.release(ci, cg).unwrap();
        // Only b survives. The previous a/c allocation is available again.
        arenas
            .restore(
                &[resource],
                &[AllocationSnapshot {
                    resource_id: 1,
                    range: b,
                }],
            )
            .unwrap();
        assert_eq!(arenas.allocate(ResourceId(1), 4096, 4096).unwrap().0, a);
        assert_eq!(arenas.transferable_tail(b), Ok(None));
        // SAFETY: the test has no mappings or byte borrows of the inherited range.
        unsafe { arenas.retire_transferred(b) }.unwrap();
        assert_eq!(
            unsafe { arenas.retire_transferred(b) },
            Err(ResourceError::InvalidSnapshot)
        );
        assert_eq!(
            arenas.transferable_tail(b),
            Err(ResourceError::InvalidSnapshot)
        );
        for _ in 1..MAX_ALLOCATIONS {
            arenas.allocate(ResourceId(1), 1, 1).unwrap();
        }
        assert_eq!(
            arenas.allocate(ResourceId(1), 1, 1),
            Err(ResourceError::Capacity)
        );
        let survivor = AllocationSnapshot {
            resource_id: 1,
            range: b,
        };
        arenas.restore(&[], &[survivor]).unwrap();
        assert_eq!(arenas.transferable_tail(b), Ok(Some(b)));
        assert_eq!(
            arenas.allocate(ResourceId(1), 4096, 4096),
            Err(ResourceError::Unavailable)
        );
        assert!(arenas.live_allocations().contains(&survivor));
        let smaller = ResourceSnapshot {
            range: PhysicalRange::new(resource.range.start, 4096),
            initialized: 0,
            ..resource
        };
        arenas.restore(&[smaller], &[survivor]).unwrap();
        assert!(arenas.live_allocations().contains(&survivor));
        assert_eq!(
            arenas.allocate(ResourceId(1), 1, 1).unwrap().0,
            smaller.range
        );
        assert_eq!(arenas.transferable_tail(b), Ok(Some(b)));
        // SAFETY: neither range has any live mapping or byte borrow.
        unsafe { arenas.retire_transferred(b) }.unwrap();
        assert!(!arenas.live_allocations().contains(&survivor));

        let crossing = AllocationSnapshot {
            range: PhysicalRange::new(smaller.range.start, 3 * 4096),
            ..survivor
        };
        arenas.restore(&[smaller], &[crossing]).unwrap();
        let tail = PhysicalRange::new(smaller.range.start + 4096, 2 * 4096);
        assert_eq!(arenas.transferable_tail(crossing.range), Ok(Some(tail)));
        // An abandoned offer must still pin the prefix and survive a snapshot.
        assert!(arenas.live_allocations().contains(&crossing));
        assert_eq!(
            arenas.allocate(ResourceId(1), 1, 1),
            Err(ResourceError::Capacity)
        );
        // SAFETY: this metadata-only transfer has no active byte borrows.
        unsafe { arenas.retire_transferred(crossing.range) }.unwrap();
        assert_eq!(
            unsafe { arenas.retire_transferred(crossing.range) },
            Err(ResourceError::InvalidSnapshot)
        );
        assert_eq!(
            arenas.transferable_tail(crossing.range),
            Err(ResourceError::InvalidSnapshot)
        );
        assert_eq!(
            arenas.allocate(ResourceId(1), 1, 1).unwrap().0,
            smaller.range
        );
    }
}
