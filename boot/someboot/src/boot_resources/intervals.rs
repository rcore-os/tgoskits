//! Bounded ownership of arena intervals, independent of firmware and locks.
use super::{
    AllocationSnapshot, MAX_ALLOCATIONS, MAX_RESOURCES, PhysicalRange, ResourceError, ResourceId,
    ResourceSnapshot,
};

#[derive(Clone, Copy)]
struct Slot {
    allocation: AllocationSnapshot,
    generation: u64,
}

/// Bounded arena metadata prepared by the boot CPU and moved to the platform.
pub struct BootResourceArena {
    pub(super) resources: [ResourceSnapshot; MAX_RESOURCES],
    slots: [Slot; MAX_ALLOCATIONS],
    generation: u64,
}
impl BootResourceArena {
    #[cfg(any(feature = "boot-resources", test, feature = "test-fixtures"))]
    pub(super) const fn new() -> Self {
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

    #[cfg(any(test, feature = "test-fixtures", all(efi, feature = "boot-resources")))]
    pub(super) fn restore(
        &mut self,
        resources: &[ResourceSnapshot],
        live: &[AllocationSnapshot],
    ) -> Result<(), ResourceError> {
        if resources.len() > MAX_RESOURCES || live.len() > MAX_ALLOCATIONS {
            return Err(ResourceError::Capacity);
        }
        let mut next = Self::new();
        // Never reuse a generation even across restoration of the same arena.
        next.generation = self.generation;
        for (i, resource) in resources.iter().enumerate() {
            resource.validate()?;
            if resources[..i]
                .iter()
                .any(|r| r.id == resource.id || r.range.overlaps(resource.range))
            {
                return Err(ResourceError::Overlap);
            }
            next.resources[i] = *resource;
        }
        for allocation in live {
            if !allocation.valid_for(resources) {
                return Err(ResourceError::InvalidSnapshot);
            }
            // Detached or truncated arenas still have live objects. Keep those
            // slots independently of capacity so they can be forwarded/retired.
            next.insert(*allocation)?;
        }
        *self = next;
        Ok(())
    }

    /// Restores resource and live-allocation snapshots for host tests.
    ///
    /// This uses the same validation and bounded slot storage as the boot
    /// handoff restore path, without requiring firmware.
    #[cfg(feature = "test-fixtures")]
    pub fn from_snapshots(
        resources: &[ResourceSnapshot],
        live: &[AllocationSnapshot],
    ) -> Result<Self, ResourceError> {
        let mut arena = Self::new();
        arena.restore(resources, live)?;
        Ok(arena)
    }

    fn insert(&mut self, allocation: AllocationSnapshot) -> Result<(usize, u64), ResourceError> {
        if self
            .slots
            .iter()
            .any(|s| s.allocation.range.overlaps(allocation.range))
        {
            return Err(ResourceError::Overlap);
        }
        let index = self
            .slots
            .iter()
            .position(|s| s.allocation.resource_id == 0)
            .ok_or(ResourceError::Capacity)?;
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or(ResourceError::Capacity)?;
        self.slots[index] = Slot {
            allocation,
            generation: self.generation,
        };
        Ok((index, self.generation))
    }

    /// Reserves a physical range and returns its slot and generation.
    pub fn allocate(
        &mut self,
        id: ResourceId,
        bytes: u64,
        alignment: u64,
    ) -> Result<(PhysicalRange, usize, u64), ResourceError> {
        if id.0 == 0 || bytes == 0 || !alignment.is_power_of_two() {
            return Err(ResourceError::InvalidRequest);
        }
        let bytes = bytes
            .checked_next_multiple_of(super::PAGE_SIZE)
            .ok_or(ResourceError::Capacity)?;
        let alignment = alignment.max(super::PAGE_SIZE);
        let resource = *self
            .resources
            .iter()
            .find(|r| r.id == id.0)
            .ok_or(ResourceError::Unavailable)?;
        let mut cursor = resource.range.start + resource.initialized;
        loop {
            let start = cursor
                .checked_add(alignment - 1)
                .ok_or(ResourceError::Capacity)?
                & !(alignment - 1);
            let range = PhysicalRange::new(start, bytes);
            if !resource.range.contains(range) {
                return Err(ResourceError::Capacity);
            }
            if let Some(blocker) = self
                .slots
                .iter()
                .find(|s| s.allocation.range.overlaps(range))
            {
                cursor = blocker
                    .allocation
                    .range
                    .end()
                    .ok_or(ResourceError::InvalidSnapshot)?;
                continue;
            }
            let (index, generation) = self.insert(AllocationSnapshot {
                resource_id: id.0,
                range,
            })?;
            return Ok((range, index, generation));
        }
    }

    /// Releases the reservation identified by its slot and generation.
    pub fn release(&mut self, index: usize, generation: u64) -> Result<(), ResourceError> {
        let slot = self
            .slots
            .get_mut(index)
            .ok_or(ResourceError::InvalidSnapshot)?;
        if slot.generation != generation || slot.allocation.resource_id == 0 {
            return Err(ResourceError::InvalidSnapshot);
        }
        slot.allocation = AllocationSnapshot::default();
        Ok(())
    }

    /// Returns the pages outside retained arena capacity without releasing the
    /// live allocation. `None` means the entire allocation stays in the arena.
    pub fn transferable_tail(
        &self,
        range: PhysicalRange,
    ) -> Result<Option<PhysicalRange>, ResourceError> {
        let slot = self.transferred_slot(range)?;
        let id = self.slots[slot].allocation.resource_id;
        // Restoration excludes overlaps with other arenas and guarantees the
        // receiver can retain only a prefix of this live allocation.
        let start = match self
            .resources
            .iter()
            .find(|r| r.id == id && r.range.overlaps(range))
        {
            Some(resource) => resource.range.end().ok_or(ResourceError::InvalidSnapshot)?,
            None => range.start,
        };
        let end = range.end().ok_or(ResourceError::InvalidSnapshot)?;
        Ok((start < end).then(|| PhysicalRange::new(start, end - start)))
    }

    fn transferred_slot(&self, range: PhysicalRange) -> Result<usize, ResourceError> {
        self.slots
            .iter()
            .position(|s| s.allocation.resource_id != 0 && s.allocation.range == range)
            .ok_or(ResourceError::InvalidSnapshot)
    }

    /// Retires the original reservation, including any retained prefix.
    ///
    /// Retiring consumes the live slot. Repeated calls, or calls for a range
    /// that is no longer a live allocation, return `InvalidSnapshot`.
    ///
    /// # Safety
    /// The caller must be the unique owner of this inherited allocation, with
    /// no remaining archive borrows. Any pages outside the arena must already
    /// have transferred to their new owner.
    pub unsafe fn retire_transferred(&mut self, range: PhysicalRange) -> Result<(), ResourceError> {
        let slot = self.transferred_slot(range)?;
        self.release(slot, self.slots[slot].generation)
    }

    /// Returns the resource reservations transferred into this arena.
    pub fn resources(&self) -> &[ResourceSnapshot; MAX_RESOURCES] {
        &self.resources
    }

    /// Returns all live allocations, including inherited allocations.
    pub fn live_allocations(&self) -> [AllocationSnapshot; MAX_ALLOCATIONS] {
        core::array::from_fn(|i| self.slots[i].allocation)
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
