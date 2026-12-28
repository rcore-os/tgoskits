//! Restricted single-vCPU Q35 profile. Only the donated bank is free before takeover.

use super::{
    HandoffError, X86WarmHandoff,
    protocol::{HandoffRecord, MemoryRegion, memory_kind},
};
use crate::{
    boot_resources::{AllocationSnapshot, PAGE_SIZE, PhysicalRange},
    mem::{MemoryCache, MemoryDescriptor, MemoryMapping, MemoryType},
};

const INVALID: HandoffError = HandoffError::InvalidTarget;

fn add(record: &mut HandoffRecord, start: u64, end: u64, kind: u32) -> Result<(), HandoffError> {
    if start == end {
        return Ok(());
    }
    let len = end.checked_sub(start).ok_or(INVALID)?;
    let index = record.memory_map_len as usize;
    let (used, spare) = record
        .memory_map
        .split_at_mut_checked(index)
        .ok_or(INVALID)?;
    if let Some(last) = used.last_mut()
        && last.kind == kind
        && last.range.end() == Some(start)
    {
        last.range.len += len;
        return Ok(());
    }
    *spare.first_mut().ok_or(INVALID)? = MemoryRegion::new(start, len, kind);
    record.memory_map_len += 1;
    Ok(())
}

// Only the leased bank may be freed before takeover.
fn append_previous(
    record: &mut HandoffRecord,
    bank: PhysicalRange,
    descriptors: &[MemoryDescriptor],
) -> Result<(), HandoffError> {
    use MemoryCache::{Device, Normal};
    use MemoryMapping::Mapped;
    use MemoryType::{
        BootData, FirmwareRuntime, Free, KImage, Mmio, PerCpuData, Ram, ReclaimableInitramfs,
        Reserved,
    };
    use memory_kind::{MMIO, RECLAIMABLE, RESERVED};
    let end = bank.end().ok_or(INVALID)?;
    let mut cursor = bank.start;
    for desc in descriptors {
        let start = desc.physical_start as u64;
        let stop = start
            .checked_add(desc.size_in_bytes as u64)
            .ok_or(INVALID)?;
        let kind = match (desc.memory_type, desc.mapping) {
            (Mmio | FirmwareRuntime, Mapped { cache: Device, .. }) => MMIO,
            (FirmwareRuntime, Mapped { cache: Normal, .. }) => RESERVED,
            (Reserved, mapping) if mapping == Reserved.default_mapping() => RESERVED,
            (
                Free | KImage | PerCpuData | BootData | ReclaimableInitramfs,
                Mapped {
                    cache: Normal,
                    writable: true,
                    ..
                },
            ) => RECLAIMABLE,
            (Ram, _) => continue,
            _ => return Err(INVALID),
        };
        if stop <= bank.start || start >= end {
            add(record, start, stop, kind)?;
            continue;
        }
        if !matches!(desc.memory_type, Free | ReclaimableInitramfs) {
            return Err(INVALID);
        }
        let lo = start.max(bank.start);
        let hi = stop.min(end);
        // Replacing the bank must not mask a gap or overlap.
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
    /// Builds a post-EBS Q35 plan with 2 MiB reserved for transition storage.
    ///
    /// # Safety
    /// Keep firmware tables readable and immutable, and own the mapped bank with
    /// the record at offset 64 KiB and both payloads in their declared ranges.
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
            || !bank.contains(image)
            || image.start != bank.start + (2 << 20)
            || !bank.start.is_multiple_of(2 << 20)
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
        let allocate = |record: &mut HandoffRecord, range| {
            let index = record.allocation_count as usize;
            record.allocations[index] = AllocationSnapshot {
                resource_id: index as u64 + 1,
                range,
            };
            record.allocation_count += 1;
        };
        allocate(record, image);
        add(record, bank.start, image.start, RECLAIMABLE)?;
        let mut stop = image.end().ok_or(INVALID)?;
        add(record, image.start, stop, BOOT_DATA)?;
        if archive.len != 0 {
            let len = archive
                .len
                .checked_next_multiple_of(PAGE_SIZE)
                .ok_or(INVALID)?;
            let aligned = PhysicalRange::new(archive.start, len);
            if !bank.contains(aligned) || archive.start < stop {
                return Err(INVALID);
            }
            record.archive = archive;
            allocate(record, aligned);
            add(record, stop, archive.start, FREE)?;
            stop = aligned.end().ok_or(INVALID)?;
            add(record, archive.start, stop, BOOT_DATA)?;
        }
        add(record, stop, end, FREE)?;
        append_previous(record, bank, crate::mem::memory_map())?;
        let (plan, map) = Self::prepare_with_map(
            record,
            bank.start + 65536,
            rsdp as u64,
            PhysicalRange::new(bank.start + (1 << 20), 1 << 20),
            entry,
        )?;
        let retained = |addr: usize, bytes: usize| {
            let range = PhysicalRange::new(addr as u64, bytes as u64);
            range.valid()
                && range.end().is_some_and(|limit| limit <= 1 << 31)
                && !range.overlaps(bank)
                && map.contains_kind(range.start, range.len, RESERVED)
        };
        // SAFETY: immutable firmware tables are checked before each identity read.
        unsafe { crate::acpi::validate_warm_acpi(rsdp, retained) }.ok_or(INVALID)?;
        Ok(plan)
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
            region(0x2000..0x3000, MemoryType::BootData),
            region(0x3000..0x6000, MemoryType::Free),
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
            entries[3] = region(start..0xa000, kind);
            assert!(append_previous(&mut HandoffRecord::empty(), bank, &entries).is_err());
        }

        entries[3] = region(0x6000..0xa000, MemoryType::Free);
        entries[4] = region(0xa000..0xb000, MemoryType::Reserved);
        entries[4].mapping = MemoryMapping::NoMap;
        assert!(append_previous(&mut HandoffRecord::empty(), bank, &entries).is_err());

        entries[4] = region(0xa000..0xb000, MemoryType::FirmwareRuntime);
        for (cache, expected) in [
            (MemoryCache::Device, Ok(MMIO)),
            (MemoryCache::Normal, Ok(RESERVED)),
            (MemoryCache::Uncached, Err(INVALID)),
        ] {
            entries[4].mapping = MemoryMapping::Mapped {
                cache,
                writable: false,
                executable: false,
            };
            let mut record = HandoffRecord::empty();
            let result = append_previous(&mut record, bank, &entries);
            assert_eq!(result.map(|_| record.memory_map[3].kind), expected);
        }
    }
}
