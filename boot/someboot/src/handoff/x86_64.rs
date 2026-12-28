//! Prepare the last, allocation-free step of a single-CPU x86 handoff.
use super::{
    HandoffError,
    memory::{BootMap, slice_covers_kind},
    protocol::{FirmwareDisplay, HandoffRecord, memory_kind},
};
use crate::boot_resources::PhysicalRange;

/// A checked x86 entry and stack with a post-EBS record and ACPI 2 RSDP.
/// The loader retains ownership of the backing memory until transfer.
#[must_use]
pub struct X86WarmHandoff {
    entry: usize,
    stack_top: usize,
    record: usize,
    rsdp: usize,
}

impl HandoffRecord {
    // Retired images also project to RECLAIMABLE. Check the original grant.
    pub(crate) fn transition_storage(&self, map: &BootMap, range: PhysicalRange) -> bool {
        use memory_kind::{RECLAIMABLE, RESERVED};
        range.valid()
            && !range.overlaps(self.caller_image)
            && (map.contains_kind(range.start, range.len, RESERVED)
                || (map.contains_kind(range.start, range.len, RECLAIMABLE)
                    && self
                        .memory_map
                        .get(..self.memory_map_len as usize)
                        .is_some_and(|regions| slice_covers_kind(regions, range, RECLAIMABLE))))
    }
}

impl X86WarmHandoff {
    /// Checks physical entry, stack and record placement for a post-EBS handoff.
    /// Requires reserved ACPI tables and no resource pools or inherited display.
    pub fn prepare(
        record: &HandoffRecord,
        record_address: u64,
        rsdp_address: u64,
        stack: PhysicalRange,
        entry: u64,
    ) -> Result<Self, HandoffError> {
        Self::prepare_with_map(record, record_address, rsdp_address, stack, entry)
            .map(|(plan, _)| plan)
    }

    pub(super) fn prepare_with_map(
        record: &HandoffRecord,
        record_address: u64,
        rsdp_address: u64,
        stack: PhysicalRange,
        entry: u64,
    ) -> Result<(Self, BootMap), HandoffError> {
        let (_, map) = record.validate_with_map()?;
        let map = map.ok_or(HandoffError::InvalidProtocol)?;
        if record.resource_count != 0 || record.display != FirmwareDisplay::default() {
            return Err(HandoffError::InvalidProtocol);
        }

        let info = PhysicalRange::new(record_address, size_of::<HandoffRecord>() as u64);
        let rsdp = PhysicalRange::new(rsdp_address, size_of::<acpi::rsdp::Rsdp>() as u64);
        let top = stack.end().ok_or(HandoffError::InvalidTarget)?;
        if !record.image.contains(PhysicalRange::new(entry, 1))
            || !record_address.is_multiple_of(align_of::<HandoffRecord>() as u64)
            || stack.len < size_of::<usize>() as u64
            || !top.is_multiple_of(16)
            || stack.overlaps(info)
            || stack.overlaps(rsdp)
            || info.overlaps(rsdp)
            || !record.transition_storage(&map, info)
            || !record.transition_storage(&map, stack)
            || rsdp.overlaps(record.caller_image)
            || !rsdp.valid()
            || !map.contains_kind(rsdp.start, rsdp.len, memory_kind::RESERVED)
        {
            return Err(HandoffError::InvalidTarget);
        }
        let plan = Self {
            entry: entry as usize,
            stack_top: top as usize,
            record: record_address as usize,
            rsdp: rsdp_address as usize,
        };
        Ok((plan, map))
    }

    /// Transfers control to the checked, non-returning entry.
    ///
    /// # Safety
    /// Quiesce other CPUs, DMA and producers. Disable interrupts and preemption.
    /// Identity-map the unchanged record, firmware, executable target and ample
    /// exclusive stack through takeover. The entry must accept the handoff ABI.
    pub unsafe fn enter(self) -> ! {
        // SAFETY: the caller guarantees the target ABI, mappings and CPU state.
        unsafe {
            ax_cpu::boot::jump_to_with_args(self.entry, self.stack_top, self.record, self.rsdp)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{boot_resources::AllocationSnapshot, handoff::protocol::MemoryRegion};

    #[test]
    fn warm_transfer_checks_all_live_ranges_before_commit() {
        let mut record = HandoffRecord::empty();
        record.caller_image = PhysicalRange::new(0x80000, 0x1000);
        record.image = PhysicalRange::new(0x40000, 0x3000);
        record.allocation_count = 1;
        record.allocations[0] = AllocationSnapshot {
            resource_id: 1,
            range: record.image,
        };
        let region = MemoryRegion::new;
        record.memory_map_len = 4;
        record.memory_map[..4].copy_from_slice(&[
            region(0x2000, 0x1e000, memory_kind::RESERVED),
            region(0, 0x2000, memory_kind::RESERVED),
            region(0x20000, 0x20000, memory_kind::FREE),
            region(0x40000, 0x3000, memory_kind::BOOT_DATA),
        ]);
        let check = |record: &HandoffRecord, info, rsdp, top: u64, entry| {
            let stack = PhysicalRange::new(top - 0x10000, 0x10000);
            X86WarmHandoff::prepare(record, info, rsdp, stack, entry)
        };
        for (info, rsdp, top, entry) in [
            (0x1001, 0x9000, 0x20000, 0x40150),
            (0x1000, 0x1000, 0x20000, 0x40150),
            (0x1000, 0x1fff0, 0x20000, 0x40150),
            (0x1000, 0x9000, 0x20010, 0x40150),
            (0x1000, 0x9000, 0x1fff8, 0x40150),
            (0x1000, 0x9000, 0x20000, 0x43000),
            (0x1000, u64::MAX, 0x20000, 0x40150),
        ] {
            let result = check(&record, info, rsdp, top, entry);
            assert_eq!(result.err(), Some(HandoffError::InvalidTarget));
        }
        let plan = check(&record, 0x1000, 0x9000, 0x20000, 0x40150).unwrap();
        assert_eq!((plan.entry, plan.stack_top), (0x40150, 0x20000));
        assert_eq!((plan.record, plan.rsdp), (0x1000, 0x9000));

        // The stack spans two out-of-order temporary regions.
        record.memory_map[0] = region(0x18000, 0x8000, memory_kind::RECLAIMABLE);
        record.memory_map[4] = region(0x10000, 0x8000, memory_kind::RECLAIMABLE);
        record.memory_map_len = 5;
        record.memory_map[1] = region(0x1000, 0x7000, memory_kind::RECLAIMABLE);
        record.memory_map[2] = region(0x8000, 0x8000, memory_kind::RESERVED);
        assert!(check(&record, 0x1000, 0x9000, 0x20000, 0x40150).is_ok());
        assert!(check(&record, 0x1000, 0x7000, 0x20000, 0x40150).is_err());
        record.display = FirmwareDisplay {
            base: 0xa000,
            length: 4096,
            width: 32,
            height: 32,
            stride: 128,
            fourcc: rdif_image_core::FourCc::XRGB8888.0,
        };
        record.validate().unwrap();
        let result = check(&record, 0x1000, 0x9000, 0x20000, 0x40150);
        assert_eq!(result.err(), Some(HandoffError::InvalidProtocol));
        record.display = FirmwareDisplay::default();
        // KIMAGE also projects to RECLAIMABLE but is not a transition lease.
        record.memory_map[1].kind = memory_kind::KIMAGE;
        assert!(check(&record, 0x1000, 0x9000, 0x20000, 0x40150).is_err());
    }
}
