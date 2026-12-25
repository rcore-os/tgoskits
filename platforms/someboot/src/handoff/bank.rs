//! Restricted single-vCPU Q35 profile. Only the donated bank can be reused.
use ranges_ext::RangeOp;

use super::{
    HandoffError, X86WarmHandoff,
    protocol::{HandoffRecord, MemoryRegion, memory_kind},
};
use crate::{
    boot_resources::{AllocationSnapshot, PhysicalRange},
    mem::MemoryType,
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

impl X86WarmHandoff {
    /// Creates a post-EBS record for one isolated, contiguous low-memory bank.
    /// The first 2 MiB hold transition tables, record and stack. No memory
    /// outside this bank will enter the receiver's free list.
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
        use memory_kind::{BOOT_DATA, FREE, MMIO, RESERVED};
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
        add(record, bank.start, image.start, RESERVED)?;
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
        // Omit outgoing RAM entirely. Preserve firmware reservations and MMIO
        // from the original platform map instead of guessing the ACPI range.
        for desc in crate::mem::memory_map() {
            let kind = match desc.memory_type {
                MemoryType::Mmio => MMIO,
                MemoryType::Reserved | MemoryType::FirmwareRuntime => RESERVED,
                _ => continue,
            };
            let r = desc.range();
            add(record, r.start as u64, r.end as u64, kind)?;
        }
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
