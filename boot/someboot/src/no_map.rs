//! Page exclusions derived from the current DTB, without persistent registration.

use core::ops::Range;

use heapless::Vec;
use kernutil::memory::{MemoryDescriptor, MemoryMapping, MemoryType};
use ranges_ext::{RangeError, RangeOp, VecOp};
#[cfg(target_os = "uefi")]
use uefi_raw::table::boot::PAGE_SIZE;

#[cfg(not(target_os = "uefi"))]
use crate::consts::PAGE_SIZE;

pub(crate) const BOOT_INPUT_MAP_CAPACITY: usize = 512;
// Each committed subrange can split its backing range at two boundaries.
const BOOT_ALLOCATION_RANGES: usize = 3; // DTB, per-CPU areas, and page tables.
const BOOT_CONSOLE_RANGES: usize = 1;
pub(crate) const MEMORY_MAP_CAPACITY: usize =
    BOOT_INPUT_MAP_CAPACITY + 2 * (BOOT_ALLOCATION_RANGES + BOOT_CONSOLE_RANGES);

/// Bounded list of physical memory descriptors produced during boot.
pub type MemoryMap = heapless::Vec<MemoryDescriptor, MEMORY_MAP_CAPACITY>;

const MAX_REGIONS: usize = 128;

/// A malformed or unrepresentable boot memory exclusion.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum NoMapError {
    /// The flattened device tree or its no-map reservation encoding is invalid.
    #[error("invalid FDT reservation encoding")]
    InvalidFdt,
    /// The physical range is empty, reversed, or overflows the address space.
    #[error("invalid or overflowing physical memory range")]
    InvalidRange,
    /// More page-exclusion regions were encountered than the bounded list holds.
    #[error("boot memory range capacity exceeded")]
    Capacity,
    /// A required boot mapping intersects an FDT no-map region.
    #[error("required mapping overlaps FDT no-map pages: {start:#x}..{end:#x}")]
    MappingConflict {
        /// Inclusive start address of the conflicting mapping.
        start: usize,
        /// Exclusive end address of the conflicting mapping.
        end: usize,
    },
    /// A boot mapping workspace is already owned by another operation.
    #[error("boot mapping workspace is already in use")]
    MappingPlanBusy,
    /// A physical memory reservation or mapping policy could not be applied.
    #[error("failed to reserve physical memory")]
    ReservationConflict,
}

/// Sorted, merged page exclusions derived from the current FDT.
///
/// Values are short lived snapshots, never an additional reservation registry.
/// At most 128 disjoint regions are supported.
#[derive(Debug, Default)]
pub struct NoMapRegions {
    ranges: Vec<Range<usize>, MAX_REGIONS>,
}

impl NoMapRegions {
    /// Derives exclusions from all static no-map reg tuples in the current DTB.
    /// An absent DTB has no exclusions; malformed or excessive input fails.
    /// Firmware may place its input DTB in an excluded region; `save_fdt`
    /// validates the RAM copy before boot page tables are constructed.
    #[cfg(not(target_os = "uefi"))]
    pub fn current() -> Result<Self, NoMapError> {
        if crate::fdt::fdt_addr_phys().is_none() {
            return Ok(Self::default());
        }
        let bytes = crate::fdt::fdt_bytes().ok_or(NoMapError::InvalidFdt)?;
        Self::from_fdt(bytes)
    }

    /// Checks bounded binary framing and static reservation encodings, then
    /// derives no-map exclusions without validating every device binding.
    /// No firmware state or physical allocation is modified.
    pub fn from_fdt(bytes: &[u8]) -> Result<Self, NoMapError> {
        no_map_regions(&checked_memory_tree(bytes)?)
    }

    pub(crate) fn insert(&mut self, range: Range<usize>) -> Result<(), NoMapError> {
        let mut range = page_range(range)?;
        let mut index = 0;
        while index < self.ranges.len() {
            let existing = &self.ranges[index];
            if existing.end < range.start || range.end < existing.start {
                index += 1;
            } else {
                range.start = range.start.min(existing.start);
                range.end = range.end.max(existing.end);
                self.ranges.remove(index);
            }
        }
        self.ranges.push(range).map_err(|_| NoMapError::Capacity)?;
        self.ranges.sort_unstable_by_key(|range| range.start);
        Ok(())
    }

    pub(crate) fn clear(&mut self) {
        self.ranges.clear();
    }

    pub(crate) fn ranges(&self) -> &[Range<usize>] {
        &self.ranges
    }

    /// Records excluded pages in the canonical inventory, including gaps
    /// that later platform reservations could otherwise fill. The caller
    /// first checks that no live resource intersects these pages.
    pub(crate) fn apply(&self, map: &mut MemoryMap) -> Result<(), NoMapError> {
        // Inserting KImage may append a lower address after higher regions.
        // Both partition points below require physical address order.
        map.sort_unstable_by_key(|entry| entry.physical_start);
        for excluded in self.ranges() {
            let first = map.partition_point(|region| region.range().end <= excluded.start);
            let after = map.partition_point(|region| region.physical_start < excluded.end);
            let overlaps = &map[first..after];
            let before = overlaps
                .first()
                .filter(|region| region.physical_start < excluded.start)
                .map(|region| region.clone_with_range(region.physical_start..excluded.start));
            let after_range = overlaps
                .last()
                .filter(|region| excluded.end < region.range().end)
                .map(|region| region.clone_with_range(excluded.end..region.range().end));
            let replacement = MemoryDescriptor {
                mapping: MemoryMapping::NoMap,
                ..MemoryDescriptor::new_with_range(excluded.clone(), MemoryType::Reserved)
            };
            let count = 1 + usize::from(before.is_some()) + usize::from(after_range.is_some());
            if map.len() - overlaps.len() + count > map.capacity() {
                return Err(NoMapError::Capacity);
            }
            drop(map.drain(first..after));
            for (index, region) in before
                .into_iter()
                .chain(core::iter::once(replacement))
                .chain(after_range)
                .enumerate()
            {
                map.insert(first + index, region)
                    .map_err(|_| NoMapError::Capacity)?;
            }
        }
        Ok(())
    }

    /// Returns all candidate RAM fragments outside excluded pages.
    pub fn subtract(
        &self,
        candidate: Range<usize>,
    ) -> Result<impl Iterator<Item = Range<usize>> + '_, NoMapError> {
        if candidate.start >= candidate.end {
            return Err(NoMapError::InvalidRange);
        }
        let Range { start, end } = candidate;
        let mut cursor = start;
        Ok(
            self.ranges[self.ranges.partition_point(|range| range.end <= start)..]
                .iter()
                .take_while(move |range| range.start < end)
                .map(|range| (range.start, range.end))
                .chain(core::iter::once((end, end)))
                .filter_map(move |(next_start, next_end)| {
                    let fragment = cursor..next_start;
                    cursor = cursor.max(next_end);
                    (!fragment.is_empty()).then_some(fragment)
                }),
        )
    }

    /// Rejects any required mapping that would expose an excluded byte.
    pub fn ensure_mappable(&self, range: Range<usize>) -> Result<(), NoMapError> {
        if range.start >= range.end {
            return Err(NoMapError::InvalidRange);
        }
        if self
            .ranges
            .iter()
            .any(|excluded| range.start < excluded.end && excluded.start < range.end)
        {
            return Err(NoMapError::MappingConflict {
                start: range.start,
                end: range.end,
            });
        }
        Ok(())
    }
}

pub(crate) fn page_range(range: Range<usize>) -> Result<Range<usize>, NoMapError> {
    if range.start >= range.end {
        return Err(NoMapError::InvalidRange);
    }
    let end = range
        .end
        .checked_next_multiple_of(PAGE_SIZE)
        .ok_or(NoMapError::InvalidRange)?;
    Ok((range.start & !(PAGE_SIZE - 1))..end)
}

/// Validates the bounded DTB framing and reservation contract before exposing
/// raw iterators to the rest of the boot planner.
pub(crate) fn checked_memory_tree(bytes: &[u8]) -> Result<fdt_raw::Fdt<'_>, NoMapError> {
    fdt_validation::ValidatedFdt::parse(bytes)
        .map(|tree| tree.as_fdt())
        .map_err(|_| NoMapError::InvalidFdt)
}

fn checked_region(address: u64, size: u64) -> Result<Range<usize>, NoMapError> {
    address.checked_add(size).ok_or(NoMapError::InvalidRange)?;
    let start =
        normalize_fdt_address(usize::try_from(address).map_err(|_| NoMapError::InvalidRange)?);
    let size = usize::try_from(size).map_err(|_| NoMapError::InvalidRange)?;
    if size == 0 {
        return Err(NoMapError::InvalidRange);
    }
    Ok(start..start.checked_add(size).ok_or(NoMapError::InvalidRange)?)
}

pub(crate) fn no_map_regions(fdt: &fdt_raw::Fdt<'_>) -> Result<NoMapRegions, NoMapError> {
    let mut exclusions = NoMapRegions::default();
    for_each_merged_reservation(fdt, false, |range| exclusions.insert(range))?;
    Ok(exclusions)
}

fn for_each_merged_reservation(
    fdt: &fdt_raw::Fdt<'_>,
    include_ordinary: bool,
    mut visit: impl FnMut(Range<usize>) -> Result<(), NoMapError>,
) -> Result<(), NoMapError> {
    let mut scratch = NoMapRegions::default();
    let mut last: Option<Range<usize>> = None;
    let mut pending = Vec::<_, { usize::BITS as usize }>::new();
    pending
        .push(0..(usize::MAX & !(PAGE_SIZE - 1)))
        .map_err(|_| NoMapError::Capacity)?;
    while let Some(window) = pending.pop() {
        scratch.clear();
        let mut start = window.end;
        let mut end = window.start;
        let mut partition = false;
        let mut collect = |range: Range<usize>| {
            let clipped = range.start.max(window.start)..range.end.min(window.end);
            if !clipped.is_empty() {
                start = start.min(clipped.start);
                end = end.max(clipped.end);
                if !partition {
                    match scratch.insert(clipped) {
                        Ok(()) => {}
                        Err(NoMapError::Capacity) => partition = true,
                        Err(error) => return Err(error),
                    }
                }
            }
            Ok(())
        };
        let tree = fdt_validation::ValidatedFdt::parse(fdt.as_slice())
            .map_err(|_| NoMapError::InvalidFdt)?;
        let mut callback_error = None;
        tree.for_each_reservation(|reservation| {
            if include_ordinary || reservation.no_map {
                match checked_region(reservation.address, reservation.size)
                    .and_then(page_range)
                    .and_then(&mut collect)
                {
                    Ok(()) => {}
                    Err(error) => callback_error = Some(error),
                }
            }
        })
        .map_err(|_| NoMapError::InvalidFdt)?;
        if let Some(error) = callback_error {
            return Err(error);
        }
        if partition {
            // A full prefix can still be joined by later input. Split the
            // occupied address span, then merge complete windows left to right.
            let middle = (start + (end - start) / 2) & !(PAGE_SIZE - 1);
            pending
                .push(middle..end)
                .map_err(|_| NoMapError::Capacity)?;
            pending
                .push(start..middle)
                .map_err(|_| NoMapError::Capacity)?;
        } else {
            for range in scratch.ranges() {
                if let Some(previous) = &mut last
                    && previous.end == range.start
                {
                    previous.end = range.end;
                } else if let Some(previous) = last.replace(range.clone()) {
                    visit(previous)?;
                }
            }
        }
    }
    if let Some(range) = last {
        visit(range)?;
    }
    Ok(())
}

pub(crate) fn normalize_fdt_address(address: usize) -> usize {
    #[cfg(target_os = "uefi")]
    {
        address
    }
    #[cfg(not(target_os = "uefi"))]
    {
        <crate::arch::Arch as crate::ArchTrait>::canonicalize_paddr(address)
    }
}

pub(crate) fn insert_memory_descriptor(
    map: &mut MemoryMap,
    mut desc: MemoryDescriptor,
) -> Result<(), RangeError<MemoryDescriptor>> {
    let range = desc.range();
    if let Some(neighbor) = map.iter().find(|entry| {
        let existing = entry.range();
        entry.mergeable(&desc) && existing.end >= range.start && range.end >= existing.start
    }) {
        // Cover an existing slot so merge_add can reuse it on a full map.
        let existing = neighbor.range();
        desc = desc.clone_with_range(range.start.min(existing.start)..range.end.max(existing.end));
    }
    map.merge_add(desc)
}

#[cfg(not(target_os = "uefi"))]
pub(crate) fn reserve_static_memory(
    map: &mut MemoryMap,
    fdt: &fdt_raw::Fdt<'_>,
) -> Result<NoMapRegions, NoMapError> {
    plan_static_memory(map, fdt, |_| Ok(()))
}

fn plan_static_memory(
    map: &mut MemoryMap,
    fdt: &fdt_raw::Fdt<'_>,
    mut visit: impl FnMut(Range<usize>) -> Result<(), NoMapError>,
) -> Result<NoMapRegions, NoMapError> {
    // The raw iterator stops at malformed tokens without reporting failure
    // to its caller. Validate the whole stream before trusting reservations.
    let fdt = checked_memory_tree(fdt.as_slice())?;
    // Check the independent exclusion limit even when ordinary reservations
    // would join the no-map ranges in the memory map.
    let exclusions = no_map_regions(&fdt)?;

    map.sort_unstable_by_key(|entry| entry.physical_start);
    let mut remaining = map.iter().cloned();
    let mut next = remaining.next();
    let mut result = MemoryMap::new();
    // Both streams are address ordered. Reserve only backing RAM. Keep MMIO
    // classified as device memory and honor no-map exclusions separately.
    for_each_merged_reservation(&fdt, true, |range| {
        visit(range.clone())?;
        while let Some(existing) = next.take() {
            let current = existing.range();
            if current.start >= range.end {
                next = Some(existing);
                break;
            }
            if current.end <= range.start
                || matches!(
                    existing.memory_type,
                    MemoryType::Mmio | MemoryType::FirmwareRuntime
                )
            {
                append_memory_descriptor(&mut result, existing)?;
            } else {
                let overlap = current.start.max(range.start)..current.end.min(range.end);
                let reservation = MemoryDescriptor::new_with_range(overlap, MemoryType::Reserved);
                if !(existing.overwritable(&reservation) || existing.mergeable(&reservation)) {
                    return Err(NoMapError::ReservationConflict);
                }
                if current.start < range.start {
                    let left = existing.clone_with_range(current.start..range.start);
                    append_memory_descriptor(&mut result, left)?;
                }
                append_memory_descriptor(&mut result, reservation)?;
                if current.end > range.end {
                    next = Some(existing.clone_with_range(range.end..current.end));
                    break;
                }
            }
            next = remaining.next();
        }
        Ok(())
    })?;
    for existing in next.into_iter().chain(remaining) {
        append_memory_descriptor(&mut result, existing)?;
    }
    *map = result;
    Ok(exclusions)
}

fn append_memory_descriptor(
    map: &mut MemoryMap,
    entry: MemoryDescriptor,
) -> Result<(), NoMapError> {
    if let Some(previous) = map.last_mut()
        && previous.mergeable(&entry)
        && previous.range().end == entry.physical_start
    {
        previous.size_in_bytes += entry.size_in_bytes;
        return Ok(());
    }
    map.push(entry).map_err(|_| NoMapError::Capacity)
}

#[cfg(efi)]
pub mod efi;

/// Project the tree and, once loaded, the kernel onto a freshly classified
/// inventory. The callback must only plan allocations: later checks can fail.
/// Platform resources and subsequent EFI changes still require the EBS check.
#[cfg(efi)]
pub fn plan_efi_reservations(
    tree: &fdt_validation::ValidatedFdt<'_>,
    map: &mut MemoryMap,
    kernel: Option<Range<usize>>,
    visit: impl FnMut(Range<usize>) -> Result<(), NoMapError>,
) -> Result<(), NoMapError> {
    let exclusions = plan_static_memory(map, &tree.as_fdt(), visit)?;
    if let Some(kernel) = kernel {
        if kernel.is_empty() {
            return Err(NoMapError::InvalidRange);
        }
        let image = MemoryDescriptor::new_with_range(kernel, MemoryType::KImage);
        insert_memory_descriptor(map, image).map_err(|error| match error {
            RangeError::Capacity => NoMapError::Capacity,
            RangeError::Conflict { .. } => NoMapError::ReservationConflict,
        })?;
    }
    exclusions.apply(map)?;
    if map.len() > BOOT_INPUT_MAP_CAPACITY {
        return Err(NoMapError::Capacity);
    }
    Ok(())
}
