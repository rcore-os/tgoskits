//! Page exclusions derived from the current DTB, without persistent registration.

use core::ops::Range;

use heapless::Vec;
use ranges_ext::RangeOp;

use super::{MemoryDescriptor, MemoryMap, MemoryMapping, MemoryType};
use crate::consts::PAGE_SIZE;

pub(super) const MAX_REGIONS: usize = 128;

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
        crate::fdt::no_map_regions(&crate::fdt::checked_memory_tree(bytes)?)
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

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use super::*;

    #[test]
    fn reserved_ram_mapping_excludes_no_map_and_rejects_required_backing() {
        let word =
            |structure: &mut Vec<u8>, value: u32| structure.extend_from_slice(&value.to_be_bytes());
        let mut structure = Vec::new();
        word(&mut structure, 1);
        word(&mut structure, 0);
        word(&mut structure, 1);
        structure.extend_from_slice(b"reserved-memory\0");
        for (offset, value) in [
            (0, &2u32.to_be_bytes()[..]),
            (15, &2u32.to_be_bytes()[..]),
            (27, &[][..]),
        ] {
            word(&mut structure, 3);
            word(&mut structure, value.len() as u32);
            word(&mut structure, offset);
            structure.extend_from_slice(value);
        }
        word(&mut structure, 1);
        structure.extend_from_slice(b"pool\0\0\0\0");
        word(&mut structure, 3);
        word(&mut structure, 16);
        word(&mut structure, 34);
        structure.extend_from_slice(&0x2001u64.to_be_bytes());
        structure.extend_from_slice(&0x1000u64.to_be_bytes());
        for value in [3, 0, 38, 2, 2, 2, 9] {
            word(&mut structure, value);
        }
        let strings = b"#address-cells\0#size-cells\0ranges\0reg\0no-map\0";
        let mut bytes = alloc::vec![0u8; 56];
        let total = 56 + structure.len() + strings.len();
        for (index, value) in [
            0xd00dfeed,
            total as u32,
            56,
            (56 + structure.len()) as u32,
            40,
            17,
            16,
            0,
            strings.len() as u32,
            structure.len() as u32,
        ]
        .into_iter()
        .enumerate()
        {
            bytes[index * 4..index * 4 + 4].copy_from_slice(&value.to_be_bytes());
        }
        bytes.extend_from_slice(&structure);
        bytes.extend_from_slice(strings);
        let excluded = NoMapRegions::from_fdt(&bytes).unwrap();
        let mut map = MemoryMap::new();
        let mut runtime =
            MemoryDescriptor::new_with_range(0x1000..0x9000, MemoryType::FirmwareRuntime);
        runtime.mapping = MemoryMapping::Mapped {
            cache: crate::mem::MemoryCache::Uncached,
            writable: false,
            executable: false,
        };
        map.push(runtime.clone()).unwrap();
        for kind in [
            MemoryType::FirmwareRuntime,
            MemoryType::KImage,
            MemoryType::PerCpuData,
            MemoryType::BootData,
            MemoryType::ReclaimableInitramfs,
            MemoryType::BootReclaimable,
        ] {
            let required = [MemoryDescriptor::new_with_range(0x3000..0x5000, kind)];
            assert!(matches!(
                crate::mem::check_required_memory(&required, &excluded),
                Err(NoMapError::MappingConflict { .. })
            ));
        }
        NoMapRegions::default().apply(&mut map).unwrap();
        assert_eq!(map.as_slice(), &[runtime.clone()]);

        // A regular reservation can carry its own policy on either side of
        // the exclusion. The excluded pages themselves skip both mappings.
        runtime.memory_type = MemoryType::Reserved;
        map[0] = runtime.clone();
        excluded.apply(&mut map).unwrap();
        assert_eq!(
            map.as_slice(),
            &[
                runtime.clone_with_range(0x1000..0x2000),
                MemoryDescriptor {
                    mapping: MemoryMapping::NoMap,
                    ..MemoryDescriptor::new_with_range(0x2000..0x4000, MemoryType::Reserved)
                },
                runtime.clone_with_range(0x4000..0x9000),
            ]
        );

        // Later platform ranges can fill gaps in the firmware inventory.
        // The exclusion must survive even where no descriptor covered it.
        map.clear();
        map.push(runtime.clone_with_range(0x1000..0x3000)).unwrap();
        map.push(runtime.clone_with_range(0x5000..0x9000)).unwrap();
        excluded.apply(&mut map).unwrap();
        assert_eq!(
            map.as_slice(),
            &[
                runtime.clone_with_range(0x1000..0x2000),
                MemoryDescriptor {
                    mapping: MemoryMapping::NoMap,
                    ..MemoryDescriptor::new_with_range(0x2000..0x4000, MemoryType::Reserved)
                },
                runtime.clone_with_range(0x5000..0x9000),
            ]
        );
    }
}
