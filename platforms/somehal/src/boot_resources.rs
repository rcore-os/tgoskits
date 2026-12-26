//! Runtime access to the resource pool transferred by the boot CPU.

use ax_sync::RawSpinLock;
pub use someboot::boot_resources::{
    AllocationSnapshot, MAX_ALLOCATIONS, MAX_RESOURCES, PhysicalRange, ResourceError, ResourceId,
    ResourceSnapshot,
};
use someboot::boot_resources::{BootResourceArena, take_boot_arena};

static ARENA: RawSpinLock<Option<BootResourceArena>> = RawSpinLock::new(None);

/// # Safety
/// The bound primary CPU must call once with IRQs masked, before concurrent readers.
pub(crate) unsafe fn initialize() {
    // SAFETY: this is the one transfer from the boot CPU to the platform.
    let Some(arena) = (unsafe { take_boot_arena() }) else {
        return;
    };
    // SAFETY: the primary is the sole caller and local IRQs are already masked.
    let mut slot = unsafe { ARENA.lock_raw() };
    *slot = Some(arena);
}

/// Owns an exclusive reservation in the runtime pool until it is dropped.
#[derive(Debug)]
pub struct Allocation {
    range: PhysicalRange,
    slot: usize,
    generation: u64,
}

impl Allocation {
    /// Returns the physical range of this reservation.
    pub fn range(&self) -> PhysicalRange {
        self.range
    }
}

impl Drop for Allocation {
    fn drop(&mut self) {
        ARENA
            .lock_irqsave()
            .as_mut()
            .expect("live resource allocation has a platform owner")
            .release(self.slot, self.generation)
            .expect("live resource allocation owner");
    }
}

/// Reserves exclusive pages from an application-declared arena.
/// Size and alignment are rounded up to at least one page.
pub fn allocate(id: ResourceId, bytes: u64, alignment: u64) -> Result<Allocation, ResourceError> {
    let (range, slot, generation) = ARENA
        .lock_irqsave()
        .as_mut()
        .ok_or(ResourceError::Unavailable)?
        .allocate(id, bytes, alignment)?;
    Ok(Allocation {
        range,
        slot,
        generation,
    })
}

/// Resource reservations and live allocations captured under the same lock.
pub struct ResourcePoolSnapshot {
    /// Declared resource reservations; unused entries have a zero identity.
    pub resources: [ResourceSnapshot; MAX_RESOURCES],
    /// Currently live allocations; unused entries have a zero identity.
    pub allocations: [AllocationSnapshot; MAX_ALLOCATIONS],
}

/// Returns a snapshot of the installed resource pool.
pub fn snapshot() -> ResourcePoolSnapshot {
    let pool = ARENA.lock_irqsave();
    match pool.as_ref() {
        Some(arena) => ResourcePoolSnapshot {
            resources: *arena.resources(),
            allocations: arena.live_allocations(),
        },
        None => ResourcePoolSnapshot {
            resources: [ResourceSnapshot::default(); MAX_RESOURCES],
            allocations: [AllocationSnapshot::default(); MAX_ALLOCATIONS],
        },
    }
}

/// Returns the immutable contents installed before firmware services ended.
pub fn initial_contents(id: ResourceId) -> Option<&'static [u8]> {
    let resource = ARENA
        .lock_irqsave()
        .as_ref()?
        .resources()
        .iter()
        .copied()
        .find(|resource| id.0 != 0 && resource.id == id.0 && resource.initialized != 0)?;
    let address = usize::try_from(resource.range.start).ok()?;
    let len = usize::try_from(resource.initialized).ok()?;
    let pointer = someboot::mem::phys_to_virt(address);
    // SAFETY: the installed prefix stays mapped and reserved. Allocations start
    // after this immutable prefix and cannot reclaim its storage.
    Some(unsafe { core::slice::from_raw_parts(pointer.cast_const(), len) })
}

/// Without a platform pool no capacity was retained. An installed pool,
/// however, must account for the inherited allocation in its live slots.
pub(crate) fn archive_tail(range: PhysicalRange) -> Result<Option<PhysicalRange>, ResourceError> {
    match ARENA.lock_irqsave().as_ref() {
        Some(arena) => arena.transferable_tail(range),
        None => Ok(Some(range)),
    }
}

/// Retires the inherited archive allocation after an accepted transfer or
/// when the whole allocation stays in the resource arena.
///
/// A missing archive slot is returned as an error instead of panicking. Once
/// retired, the slot is gone, so a repeated call returns `Err` and cannot
/// release the same inherited range twice.
///
/// # Safety
/// The unique archive owner must have ended its borrows and transferred any
/// tail returned by `archive_tail` before releasing the retained prefix.
pub(crate) unsafe fn retire_archive(range: PhysicalRange) -> Result<(), ResourceError> {
    let mut pool = ARENA.lock_irqsave();
    match pool.as_mut() {
        Some(arena) => {
            // SAFETY: only the unique archive owner can retire this inherited slot.
            // The installed pool and its capacities never change after boot.
            unsafe { arena.retire_transferred(range) }
        }
        None => Ok(()),
    }
}

#[cfg(test)]
pub(crate) struct InstalledTestArena {
    previous: Option<BootResourceArena>,
}

#[cfg(test)]
impl InstalledTestArena {
    pub(crate) fn install(arena: BootResourceArena) -> Self {
        let previous = ARENA.lock_irqsave().replace(arena);
        Self { previous }
    }
}

#[cfg(test)]
impl Drop for InstalledTestArena {
    fn drop(&mut self) {
        *ARENA.lock_irqsave() = self.previous.take();
    }
}
