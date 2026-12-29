//! Physical ownership carried by the kexec record, separate from its wire format.

use super::{
    KexecBootInfo, KexecError, MAX_MAP_ENTRIES, MAX_RECLAIM_RANGES, MapEntry, WINDOW_SIZE,
    map_kind::{self, BOOT_DATA, FREE, KIMAGE, PER_CPU, RECLAIMABLE, RESERVED},
};
use crate::{
    boot_cell::BootCell,
    boot_resources::PhysicalRange,
    consts::PAGE_SIZE,
    handoff::{memory::BootMap, protocol::MemoryRegion},
    mem::{MemoryDescriptor, MemoryType},
};

// The original boot map stays immutable once published. Only an acknowledged
// allocator transfer authorizes reclassifying a retired range on a later hop.
static TRANSFERRED: BootCell<Option<u32>> = BootCell::new(None);
const _: () = assert!(MAX_RECLAIM_RANGES <= u32::BITS as usize);

type Map = BootMap<MAX_MAP_ENTRIES>;

struct InitrdReceipt {
    archive_pages: Option<PhysicalRange>,
    returned: PhysicalRange,
}

impl KexecBootInfo {
    /// Reserves the target allocations in the current boot map. The caller
    /// must hold the image, window, trampoline and optional initrd allocations
    /// and supply only a completed allocator receipt for the previous initrd.
    pub fn prepare_memory_map(
        &mut self,
        window: PhysicalRange,
        trampoline: PhysicalRange,
        reclaimed_initrd: Option<PhysicalRange>,
    ) -> Result<(), KexecError> {
        let mut map = boot_map(crate::mem::memory_map())?;
        if let (Some(record), Some(transferred)) = (super::record(), *TRANSFERRED) {
            record.replay_transfers(&mut map, transferred)?;
        }
        // Only the running kernel's archive can authorize a return. `self.initrd`
        // belongs to the next image and may reuse the very same pages.
        let receipt = reclaimed_initrd.map(|returned| InitrdReceipt {
            archive_pages: crate::boot_payload::reclaimable_archive_pages(),
            returned,
        });
        self.reserve_allocations(map, window, trampoline, receipt)
    }

    fn replay_transfers(&self, map: &mut Map, transferred: u32) -> Result<(), KexecError> {
        for (index, &range) in self.reclaim_ranges().iter().enumerate() {
            if transferred & (1 << index) != 0 {
                map.reclaim_kexec(range)
                    .map_err(|_| KexecError::InvalidField)?;
            }
        }
        Ok(())
    }

    fn reserve_allocations(
        &mut self,
        mut map: Map,
        window: PhysicalRange,
        trampoline: PhysicalRange,
        receipt: Option<InitrdReceipt>,
    ) -> Result<(), KexecError> {
        if window.len != WINDOW_SIZE as u64 {
            return Err(KexecError::InvalidField);
        }
        if let Some(receipt) = receipt {
            map.reclaim_initramfs(receipt.archive_pages, receipt.returned)
                .map_err(|_| KexecError::InvalidField)?;
        }
        assign(&mut map, self.image, KIMAGE, |kind| kind == FREE)?;
        assign(&mut map, window, RECLAIMABLE, |kind| kind == FREE)?;
        assign(&mut map, trampoline, RECLAIMABLE, |kind| kind == FREE)?;
        if self.initrd.len != 0 {
            let pages = page_cover(self.initrd).ok_or(KexecError::InvalidField)?;
            assign(&mut map, pages, BOOT_DATA, |kind| kind == FREE)?;
        }
        // Someboot's saved FDT occupies part of the early boot allocation;
        // the containing pages stay protected even if the blob is unaligned.
        let fdt = page_cover(self.fdt).ok_or(KexecError::InvalidField)?;
        assign(&mut map, fdt, RESERVED, |kind| {
            matches!(kind, BOOT_DATA | RESERVED)
        })?;
        // Each contiguous retirement overlay introduces at most two boundaries.
        if map.len + 2 * MAX_RECLAIM_RANGES > MAX_MAP_ENTRIES {
            return Err(KexecError::Capacity);
        }
        // Keep the handoff's contiguous 8 MiB headroom requirement. The
        // receiver plans exact FDT, CPU and page-table allocations separately.
        if !has_boot_allocation_free(&map) {
            return Err(KexecError::Capacity);
        }
        self.store_map(&map);
        Ok(())
    }

    /// Seals the final disjoint snapshot of pages the old executor still uses.
    /// The snapshot includes the reserved window and trampoline. No heap
    /// allocation is performed. On failure the record remains unchanged and
    /// the caller must not enter the target.
    pub fn seal_memory_map(&mut self, ranges: &[PhysicalRange]) -> Result<(), KexecError> {
        self.encoded_len()?;
        if ranges.len() > MAX_RECLAIM_RANGES {
            return Err(KexecError::Capacity);
        }
        let mut map = Map::from_iter(self.entries().iter().map(|entry| MemoryRegion {
            range: entry.range(),
            kind: entry.kind,
            reserved: 0,
        }))
        .map_err(|_| KexecError::Capacity)?;
        let initrd = page_cover(self.initrd);
        for (index, &range) in ranges.iter().enumerate() {
            if self.image.overlaps(range)
                || initrd.is_some_and(|initrd| initrd.overlaps(range))
                || ranges[..index]
                    .iter()
                    .any(|previous| previous.overlaps(range))
            {
                return Err(KexecError::InvalidField);
            }
            assign(&mut map, range, RECLAIMABLE, |kind| {
                matches!(kind, FREE | KIMAGE | BOOT_DATA | PER_CPU | RECLAIMABLE)
            })?;
        }
        if !has_boot_allocation_free(&map) {
            return Err(KexecError::Capacity);
        }
        // Capacity and every range have been checked. Commit both lists
        // without a fallible step or a second copy of the entire record.
        self.reclaim[..ranges.len()].copy_from_slice(ranges);
        self.reclaim_len = ranges.len() as u32;
        self.store_map(&map);
        Ok(())
    }

    fn store_map(&mut self, map: &Map) {
        for (entry, region) in self.map.iter_mut().zip(&map.regions[..map.len]) {
            *entry = MapEntry {
                start: region.range.start,
                len: region.range.len,
                kind: region.kind,
                reserved: 0,
            };
        }
        self.map_len = map.len as u32;
    }

    pub(super) fn validate_memory_map(&self) -> Result<(), KexecError> {
        let entries = self.entries();
        if entries.iter().any(|entry| {
            !entry.range().valid() || map_kind::decode(entry.kind).is_none() || entry.reserved != 0
        }) || entries
            .windows(2)
            .any(|pair| pair[0].range().end().unwrap() > pair[1].start)
            || !self.covers(self.image, KIMAGE)
            || !page_aligned(self.image)
            || !page_cover(self.fdt).is_some_and(|range| self.covers(range, RESERVED))
            || (self.initrd.len != 0
                && (!self.initrd.start.is_multiple_of(PAGE_SIZE as u64)
                    || !page_cover(self.initrd).is_some_and(|range| self.covers(range, BOOT_DATA))))
        {
            return Err(KexecError::InvalidField);
        }
        for (index, &range) in self.reclaim_ranges().iter().enumerate() {
            if !page_aligned(range)
                || !self.covers(range, RECLAIMABLE)
                || self.reclaim_ranges()[..index]
                    .iter()
                    .any(|previous| previous.overlaps(range))
            {
                return Err(KexecError::InvalidField);
            }
        }
        Ok(())
    }

    pub(super) fn validate_window(&self, window: PhysicalRange) -> Result<(), KexecError> {
        if self.covers(window, RECLAIMABLE)
            && self
                .reclaim_ranges()
                .iter()
                .any(|range| range.contains(window))
        {
            Ok(())
        } else {
            Err(KexecError::InvalidField)
        }
    }

    fn covers(&self, range: PhysicalRange, kind: u32) -> bool {
        let Some(end) = range.end() else { return false };
        let mut cursor = range.start;
        for entry in self.entries() {
            let entry_end = entry.start + entry.len;
            if entry_end <= cursor {
                continue;
            }
            if entry.start > cursor || entry.kind != kind {
                return false;
            }
            if entry_end >= end {
                return true;
            }
            cursor = entry_end;
        }
        false
    }
}

/// Offers only verified, retired hot-boot ranges to the normal allocator, once.
/// Return `true` from `transfer` only if the complete range has been transferred
/// (including any bytes used by allocator metadata). A rejection stays reserved.
/// A cold boot owns no such ranges.
///
/// # Safety
/// The primary CPU must have installed this image's stack, page tables, exception
/// vectors and CPU-local state. Call before starting any other CPU or publishing
/// runtime state, after initializing the allocator with only Free regions. The
/// callback must not reenter this operation or start runtime consumers.
pub unsafe fn complete_boot_takeover(mut transfer: impl FnMut(PhysicalRange) -> bool) {
    let Some(record) = super::record() else {
        return;
    };
    if TRANSFERRED.is_some() {
        return;
    }
    let mut transferred = 0u32;
    for (index, &range) in record.reclaim_ranges().iter().enumerate() {
        let pages = range.start as usize..range.end().unwrap() as usize;
        if !crate::mem::covers_range(
            crate::mem::memory_map(),
            &pages,
            MemoryType::BootReclaimable,
        ) {
            log::error!(
                "kexec retained {:#x}+{:#x}: no exclusive boot ownership",
                range.start,
                range.len
            );
        } else if transfer(range) {
            transferred |= 1 << index;
        }
    }
    // SAFETY: the same BSP still owns initialization; never mutate after boot.
    unsafe { TRANSFERRED.update(|slot| *slot = Some(transferred)) };
}

fn has_boot_allocation_free(map: &Map) -> bool {
    const BOOT_ALLOCATION_FLOOR: u64 = 8 * 1024 * 1024;
    map.regions[..map.len]
        .iter()
        .any(|entry| entry.kind == FREE && entry.range.len > BOOT_ALLOCATION_FLOOR)
}

fn boot_map(descriptors: &[MemoryDescriptor]) -> Result<Map, KexecError> {
    Map::from_iter(descriptors.iter().map(|entry| MemoryRegion {
        range: PhysicalRange::new(entry.physical_start as u64, entry.size_in_bytes as u64),
        kind: map_kind::encode(entry.memory_type),
        reserved: 0,
    }))
    .map_err(|_| KexecError::Capacity)
}

fn assign(
    map: &mut Map,
    range: PhysicalRange,
    kind: u32,
    owned: impl Fn(u32) -> bool,
) -> Result<(), KexecError> {
    if !range.valid() || range.start == 0 || !page_aligned(range) {
        return Err(KexecError::InvalidField);
    }
    map.assign_if(range, kind, owned)
        .map_err(|_| KexecError::InvalidField)
}

fn page_aligned(range: PhysicalRange) -> bool {
    range.start.is_multiple_of(PAGE_SIZE as u64) && range.len.is_multiple_of(PAGE_SIZE as u64)
}

pub(super) fn page_cover(range: PhysicalRange) -> Option<PhysicalRange> {
    if !range.valid() || range.start == 0 {
        return None;
    }
    let page = PAGE_SIZE as u64;
    let start = range.start & !(page - 1);
    let end = range.end()?.checked_next_multiple_of(page)?;
    Some(PhysicalRange::new(start, end - start))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_handoff_reuses_only_acknowledged_ranges() {
        let mut previous = KexecBootInfo::empty();
        let rejected = PhysicalRange::new(0x1000, 0x1000);
        let accepted = PhysicalRange::new(0x2000, 0x2000);
        previous.push_reclaim(rejected).unwrap();
        previous.push_reclaim(accepted).unwrap();
        let mut map = boot_map(&[MemoryDescriptor::new_with_range(
            0x1000..0x4000,
            MemoryType::BootReclaimable,
        )])
        .unwrap();
        assert!(map.assign(accepted, FREE).is_err());
        previous.replay_transfers(&mut map, 0b10).unwrap();
        let mut next = KexecBootInfo::empty();
        next.store_map(&map);
        assert!(next.covers(accepted, FREE));
        assert!(next.covers(rejected, RECLAIMABLE));

        for start in [0x3000, 0x4000] {
            let mut map = boot_map(&[
                MemoryDescriptor::new_with_range(0x1000..0x3000, MemoryType::BootReclaimable),
                MemoryDescriptor::new_with_range(start..0x5000, MemoryType::BootData),
            ])
            .unwrap();
            let mut before = KexecBootInfo::empty();
            before.store_map(&map);
            assert_eq!(
                previous.replay_transfers(&mut map, 0b10),
                Err(KexecError::InvalidField)
            );
            next.store_map(&map);
            assert_eq!(next.entries(), before.entries());
        }
    }

    #[test]
    fn next_handoff_only_releases_receipted_pages_of_the_boot_archive() {
        let map = boot_map(&[
            MemoryDescriptor::new_with_range(0x2000..0x3000, MemoryType::BootData),
            MemoryDescriptor::new_with_range(0x3000..0x5000, MemoryType::ReclaimableInitramfs),
            MemoryDescriptor::new_with_range(0x5000..0x7000, MemoryType::BootData),
            MemoryDescriptor::new_with_range(0x7000..0xc00000, MemoryType::Free),
        ])
        .unwrap();
        let archive = PhysicalRange::new(0x3000, 0x2000);
        let returned = PhysicalRange::new(0x4000, 0x1000);
        let mut next = KexecBootInfo::empty();
        next.fdt = PhysicalRange::new(0x6000, 0x80);
        next.image = PhysicalRange::new(0x7000, 0x1000);
        next.initrd = PhysicalRange::new(0xb000, 0x800);
        let prepare = |record: &mut KexecBootInfo, map: &Map, archive_pages, returned| {
            record.reserve_allocations(
                map.clone(),
                PhysicalRange::new(0x8000, WINDOW_SIZE as u64),
                PhysicalRange::new(0xa000, 0x1000),
                Some(InitrdReceipt {
                    archive_pages,
                    returned,
                }),
            )
        };
        prepare(&mut next, &map, Some(archive), returned).unwrap();
        assert!(next.covers(PhysicalRange::new(0x2000, 0x2000), BOOT_DATA));
        assert!(next.covers(returned, FREE));
        assert!(next.covers(PhysicalRange::new(0x5000, 0x1000), BOOT_DATA));
        assert!(next.covers(PhysicalRange::new(0xb000, 0x1000), BOOT_DATA));

        let before = next.clone();
        let mut replayed = map.clone();
        replayed.reclaim_initramfs(Some(archive), returned).unwrap();
        for (source, pages, receipt) in [
            (&map, None, returned),
            (&map, Some(archive), PhysicalRange::new(0x2000, 0x1000)),
            (&map, Some(archive), PhysicalRange::new(0x2000, 0x2000)),
            (&replayed, Some(archive), returned),
            (&replayed, Some(archive), archive),
        ] {
            assert_eq!(
                prepare(&mut next, source, pages, receipt),
                Err(KexecError::InvalidField)
            );
            assert_eq!(next, before);
        }
    }

    #[test]
    fn seal_rechecks_boot_allocation_after_reclaim_overlay() {
        let mut record = KexecBootInfo::empty();
        record.image = PhysicalRange::new(0x2000, 0x1000);
        record.fdt = PhysicalRange::new(0x8000, 0x80);
        let descriptors = [
            MemoryDescriptor::new_with_range(0x1000..0x5000, MemoryType::Free),
            MemoryDescriptor::new_with_range(0x5000..0x6000, MemoryType::Reserved),
            MemoryDescriptor::new_with_range(0x6000..0x8000, MemoryType::Free),
            MemoryDescriptor::new_with_range(0x8000..0x9000, MemoryType::BootData),
            MemoryDescriptor::new_with_range(0x100000..0xC00000, MemoryType::Free),
        ];
        let window = PhysicalRange::new(0x3000, 0x2000);
        let trampoline = PhysicalRange::new(0x6000, 0x1000);
        record
            .reserve_allocations(boot_map(&descriptors).unwrap(), window, trampoline, None)
            .unwrap();
        let ready = record.clone();
        // The protected range consumes 4 MiB of the 11 MiB Free region and
        // leaves no remaining segment above the receiver's boot floor.
        assert_eq!(
            record.seal_memory_map(&[PhysicalRange::new(0x180000, 0x400000)]),
            Err(KexecError::Capacity)
        );
        assert_eq!(record, ready);
        let retired = PhysicalRange::new(0x180000, 0x100000);
        record.seal_memory_map(&[retired]).unwrap();
        assert_eq!(record.reclaim_ranges(), &[retired]);
    }

    #[test]
    fn seal_rejects_corrupt_counts_without_replacing_the_record() {
        let mut record = KexecBootInfo::empty();
        record
            .push_map(MapEntry {
                start: 0x1000,
                len: 0x100_0000,
                kind: FREE,
                reserved: 0,
            })
            .unwrap();
        record
            .push_reclaim(PhysicalRange::new(0x1000, 0x1000))
            .unwrap();
        let mut bad_map = record.clone();
        bad_map.map_len = MAX_MAP_ENTRIES as u32 + 1;
        let mut bad_reclaim = record.clone();
        bad_reclaim.reclaim_len = MAX_RECLAIM_RANGES as u32 + 1;
        record.cmdline_len = record.cmdline.len() as u32 + 1;
        for mut invalid in [bad_map, bad_reclaim, record] {
            let before = invalid.clone();
            assert_eq!(
                invalid.seal_memory_map(&[PhysicalRange::new(0x2000, 0x1000)]),
                Err(KexecError::InvalidSize)
            );
            assert_eq!(invalid, before);
        }
    }

    #[test]
    fn rejects_unowned_or_overlapping_window_before_publishing_map() {
        let mut record = KexecBootInfo::empty();
        record.image = PhysicalRange::new(0x2000, 0x1000);
        record.fdt = PhysicalRange::new(0x8000, 0x80);
        let descriptors = [
            MemoryDescriptor::new_with_range(0x1000..0x5000, MemoryType::Free),
            MemoryDescriptor::new_with_range(0x5000..0x6000, MemoryType::Reserved),
            MemoryDescriptor::new_with_range(0x6000..0x8000, MemoryType::Free),
            MemoryDescriptor::new_with_range(0x8000..0x9000, MemoryType::BootData),
            // The receiver's boot allocator needs a Free region above its
            // floor; unrelated to the window ownership assertions.
            MemoryDescriptor::new_with_range(0x100000..0xC00000, MemoryType::Free),
        ];
        let trampoline = PhysicalRange::new(0x6000, 0x1000);
        for start in [0x1000, 0x4000, 0x4800, 0x7000] {
            assert_eq!(
                record.reserve_allocations(
                    boot_map(&descriptors).unwrap(),
                    PhysicalRange::new(start, 0x2000),
                    trampoline,
                    None,
                ),
                Err(KexecError::InvalidField)
            );
            assert!(record.entries().is_empty());
        }
        let window = PhysicalRange::new(0x3000, 0x2000);
        record
            .reserve_allocations(boot_map(&descriptors).unwrap(), window, trampoline, None)
            .unwrap();
        assert_eq!(
            record.seal_memory_map(&[PhysicalRange::new(0x4000, 0x2000)]),
            Err(KexecError::InvalidField)
        );
        // A fragmented task stack can exhaust the wire record even with a
        // small page table. A failed seal must leave the ready map reusable.
        let mut ranges: [_; MAX_RECLAIM_RANGES + 1] = core::array::from_fn(|index| {
            PhysicalRange::new(0x100000 + index as u64 * 0x2000, 0x1000)
        });
        ranges[0] = window;
        ranges[1] = trampoline;
        let ready = record.clone();
        assert_eq!(record.seal_memory_map(&ranges), Err(KexecError::Capacity));
        assert_eq!(record, ready);
        record
            .seal_memory_map(&ranges[..MAX_RECLAIM_RANGES])
            .unwrap();
        assert_eq!(record.reclaim_ranges(), &ranges[..MAX_RECLAIM_RANGES]);
        assert!(record.validate_window(window).is_ok());
        assert!(record.covers(PhysicalRange::new(0x5000, 0x1000), RESERVED));
    }
}
