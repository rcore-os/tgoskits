//! Restricted single-vCPU Q35 profile. Only the donated bank is free before takeover.

use super::{
    HandoffError, X86WarmHandoff,
    protocol::{HandoffRecord, MemoryRegion, memory_kind},
};
use crate::{
    boot_resources::{AllocationSnapshot, PhysicalRange},
    mem::{MemoryCache, MemoryDescriptor, MemoryMapping, MemoryType},
};

const INVALID: HandoffError = HandoffError::InvalidTarget;
const PAGE: u64 = 4096;

fn add(record: &mut HandoffRecord, start: u64, end: u64, kind: u32) -> Result<(), HandoffError> {
    if start == end {
        return Ok(());
    }
    let len = end.checked_sub(start).ok_or(INVALID)?;
    let slot = record
        .memory_map
        .get_mut(record.memory_map_len as usize)
        .ok_or(INVALID)?;
    *slot = MemoryRegion {
        range: PhysicalRange::new(start, len),
        kind,
        reserved: 0,
    };
    record.memory_map_len += 1;
    Ok(())
}

// The frozen map describes ownership at boot, not current allocator use.
// Only the exclusively leased target bank can be made free before takeover.
fn append_previous(
    record: &mut HandoffRecord,
    bank: PhysicalRange,
    descriptors: &[MemoryDescriptor],
) -> Result<(), HandoffError> {
    use memory_kind::{MMIO, RECLAIMABLE, RESERVED};
    let end = bank.end().ok_or(INVALID)?;
    let mut cursor = bank.start;
    for desc in descriptors {
        let start = desc.physical_start as u64;
        let stop = start
            .checked_add(desc.size_in_bytes as u64)
            .ok_or(INVALID)?;
        let kind = match desc.memory_type {
            MemoryType::Mmio => MMIO,
            MemoryType::Reserved | MemoryType::FirmwareRuntime => RESERVED,
            MemoryType::Free
            | MemoryType::KImage
            | MemoryType::PerCpuData
            | MemoryType::BootData
            | MemoryType::ReclaimableInitramfs
                if matches!(
                    desc.mapping,
                    MemoryMapping::Mapped {
                        cache: MemoryCache::Normal,
                        writable: true,
                        ..
                    }
                ) =>
            {
                RECLAIMABLE
            }
            // An address-space envelope is not an owned allocation.
            MemoryType::Ram => continue,
            _ => return Err(INVALID),
        };
        if stop <= bank.start || start >= end {
            add(record, start, stop, kind)?;
            continue;
        }
        if !matches!(
            desc.memory_type,
            MemoryType::Free | MemoryType::ReclaimableInitramfs
        ) {
            return Err(INVALID);
        }
        let lo = start.max(bank.start);
        let hi = stop.min(end);
        // The published map is ordered. No gap or overlap may be hidden by
        // the target bank replacing this part of the current inventory.
        if lo != cursor || hi <= lo {
            return Err(INVALID);
        }
        cursor = hi;
        add(record, start, lo, kind)?;
        add(record, hi, stop, kind)?;
    }
    if cursor != end {
        return Err(INVALID);
    }
    Ok(())
}

impl X86WarmHandoff {
    /// Creates a post-EBS record for one isolated, contiguous low-memory bank.
    /// The first 2 MiB hold transition tables, record and stack. The receiver
    /// must replace those and quiesce the old context before reusing them.
    ///
    /// # Errors
    /// Rejects missing ACPI, unsupported placement or an invalid v4 record.
    ///
    /// # Safety
    /// Called after EFI boot on a Q35 guest with immutable firmware tables.
    /// The bank is exclusively owned and mapped, the record sits at offset
    /// 64 KiB and both payloads have been copied into the given ranges.
    pub unsafe fn prepare_q35(
        record: &mut HandoffRecord,
        bank: PhysicalRange,
        image: PhysicalRange,
        archive: PhysicalRange,
        cmdline: &str,
        entry: u64,
    ) -> Result<Self, HandoffError> {
        use memory_kind::{BOOT_DATA, FREE, RECLAIMABLE, RESERVED};
        let end = bank.end().ok_or(INVALID)?;
        if end > 1 << 31
            || !bank.valid()
            || !bank.contains(image)
            || image.start != bank.start + (2 << 20)
            || !bank.start.is_multiple_of(2 << 20)
            || !image.len.is_multiple_of(PAGE)
        {
            return Err(INVALID);
        }
        let rsdp = crate::rsdp_addr_phys().ok_or(INVALID)?;
        let caller = crate::mem::kimage_range();
        *record = HandoffRecord::empty();
        record.caller_image = PhysicalRange::new(caller.start as u64, caller.len() as u64);
        if record.caller_image.overlaps(bank) {
            return Err(INVALID);
        }
        record.image = image;
        record.set_cmdline(cmdline)?;
        record.allocations[0] = AllocationSnapshot {
            resource_id: 1,
            range: image,
        };
        record.allocation_count = 1;
        add(record, bank.start, image.start, RECLAIMABLE)?;
        let stop = image.end().ok_or(INVALID)?;
        add(record, image.start, stop, BOOT_DATA)?;
        if archive.len != 0 {
            let aligned = PhysicalRange::new(
                archive.start,
                archive.len.checked_next_multiple_of(PAGE).ok_or(INVALID)?,
            );
            if !bank.contains(aligned) || archive.start < stop {
                return Err(INVALID);
            }
            record.archive = archive;
            record.allocations[1] = AllocationSnapshot {
                resource_id: 2,
                range: aligned,
            };
            record.allocation_count += 1;
            let limit = aligned.end().ok_or(INVALID)?;
            add(record, stop, archive.start, FREE)?;
            add(record, archive.start, limit, BOOT_DATA)?;
            add(record, limit, end, FREE)?;
        } else {
            add(record, stop, end, FREE)?;
        }
        append_previous(record, bank, crate::mem::memory_map())?;
        let retained = |addr: usize, bytes: usize| {
            let range = PhysicalRange::new(addr as u64, bytes as u64);
            range.end().is_some_and(|limit| limit <= 1 << 31)
                && !range.overlaps(bank)
                && record.memory_map[..record.memory_map_len as usize]
                    .iter()
                    .any(|m| {
                        m.kind == RESERVED
                            && m.range.start <= range.start
                            && m.range.end() >= range.end()
                    })
        };
        // SAFETY: Q35 firmware remains immutable; both table ranges must
        // lie entirely in retained firmware memory below the identity limit.
        unsafe { crate::acpi::validate_warm_acpi(rsdp, retained) }.ok_or(INVALID)?;
        Self::prepare(
            record,
            bank.start + 65536,
            rsdp as u64,
            PhysicalRange::new(bank.start + (1 << 20), 1 << 20),
            entry,
        )
    }
}

#[cfg(test)]
mod tests {
    use memory_kind::{MMIO, RECLAIMABLE, RESERVED};

    use super::*;

    #[test]
    fn bank_removes_only_owned_pages_and_defers_both_sides() {
        let bank = PhysicalRange::new(0x4000, 0x4000);
        let region = MemoryDescriptor::new_with_range;
        let mut entries = [
            region(0x1000..0x2000, MemoryType::Reserved),
            region(0x2000..0x6000, MemoryType::Free),
            region(0x6000..0xa000, MemoryType::Free),
            region(0xa000..0xb000, MemoryType::Mmio),
        ];
        let mut record = HandoffRecord::empty();
        append_previous(&mut record, bank, &entries).unwrap();
        assert_eq!(record.memory_map_len, 4);
        for (r, (start, len, kind)) in record.memory_map[..4].iter().zip([
            (0x1000, 0x1000, RESERVED),
            (0x2000, 0x2000, RECLAIMABLE),
            (0x8000, 0x2000, RECLAIMABLE),
            (0xa000, 0x1000, MMIO),
        ]) {
            assert_eq!((r.range.start, r.range.len, r.kind), (start, len, kind));
        }
        for (start, kind) in [
            (0x7000, MemoryType::Free),
            (0x5000, MemoryType::Free),
            (0x6000, MemoryType::Reserved),
            (0x6000, MemoryType::BootData),
        ] {
            entries[2] = region(start..0xa000, kind);
            assert!(append_previous(&mut HandoffRecord::empty(), bank, &entries).is_err());
        }
    }
}
