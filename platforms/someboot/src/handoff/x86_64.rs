//! Prepare the last, allocation-free step of a single-CPU x86 handoff.
use super::{
    HandoffError,
    memory::BootMap,
    protocol::{HandoffRecord, memory_kind},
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
    // The original record must grant temporary use explicitly. The receiver
    // projection alone cannot distinguish this from retired image pages.
    pub(crate) fn transition_storage(&self, map: &BootMap, range: PhysicalRange) -> bool {
        if !range.valid() || range.overlaps(self.caller_image) {
            return false;
        }
        let covers = |r: &super::protocol::MemoryRegion| {
            r.range.start <= range.start && r.range.end() >= range.end()
        };
        let explicit = self
            .memory_map
            .get(..self.memory_map_len as usize)
            .is_some_and(|rs| {
                rs.iter()
                    .any(|r| r.kind == memory_kind::RECLAIMABLE && covers(r))
            });
        map.regions[..map.len].iter().any(|r| {
            covers(r)
                && (r.kind == memory_kind::RESERVED
                    || (explicit && r.kind == memory_kind::RECLAIMABLE))
        })
    }
}

impl X86WarmHandoff {
    /// Checks the layout before stopping any services. All addresses are physical.
    /// The record may still reside in the loader's virtual mapping. Its final
    /// location and stack must stay protected until takeover. The RSDP must
    /// remain in a disjoint permanent firmware reservation.
    ///
    /// # Errors
    /// Propagates record validation errors. Returns [`HandoffError::InvalidTarget`]
    /// for invalid placement and [`HandoffError::InvalidProtocol`] for unsupported
    /// boot services or resource pools.
    pub fn prepare(
        record: &HandoffRecord,
        record_address: u64,
        rsdp_address: u64,
        stack: PhysicalRange,
        entry: u64,
    ) -> Result<Self, HandoffError> {
        record.validate()?;
        if !record.boot_services_exited() || record.resource_count != 0 {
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
        {
            return Err(HandoffError::InvalidTarget);
        }

        // Projection coalesces adjacent reservations. It never creates or
        // reassigns RESERVED, whose map entries may start at physical zero.
        let map = record.receiver_map(&[])?;
        if !record.transition_storage(&map, info)
            || !record.transition_storage(&map, stack)
            || !rsdp.valid()
            || rsdp.overlaps(record.caller_image)
            || !map.regions[..map.len].iter().any(|r| {
                r.kind == memory_kind::RESERVED
                    && r.range.start <= rsdp.start
                    && r.range.end() >= rsdp.end()
            })
        {
            return Err(HandoffError::InvalidTarget);
        }
        Ok(Self {
            entry: entry as usize,
            stack_top: top as usize,
            record: record_address as usize,
            rsdp: rsdp_address as usize,
        })
    }

    /// Consumes this plan after the caller has installed the transition mappings.
    ///
    /// # Safety
    /// Run once on the last CPU with interrupts and preemption disabled, all
    /// producers stopped and no outstanding DMA. The loader must keep the
    /// checked record unchanged at its final address, retain readable firmware
    /// tables and install an identity mapping for all target accesses. The
    /// exclusive stack must be large enough for the receiver. The verified
    /// executable entry must accept this ABI and never return. No abandoned
    /// mappings or allocations may be reused until takeover is complete.
    pub unsafe fn enter(self) -> ! {
        // SAFETY: the loader retains the checked ranges and guarantees the
        // executable target, live mappings and exclusive terminal CPU state.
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
        let region = |start, len, kind| MemoryRegion {
            range: PhysicalRange::new(start, len),
            kind,
            ..MemoryRegion::default()
        };
        record.memory_map_len = 4;
        record.memory_map[..4].copy_from_slice(&[
            region(0x2000, 0x1e000, memory_kind::RESERVED),
            region(0, 0x2000, memory_kind::RESERVED),
            region(0x20000, 0x20000, memory_kind::FREE),
            region(0x40000, 0x3000, memory_kind::BOOT_DATA),
        ]);
        let check = |info, rsdp, top: u64, entry| {
            X86WarmHandoff::prepare(
                &record,
                info,
                rsdp,
                PhysicalRange::new(top - 0x10000, 0x10000),
                entry,
            )
        };
        // A record crossing adjacent reservations is valid. Moving a live
        // object across the free boundary or into the stack is not.
        for (info, rsdp, top, entry) in [
            (0x1001, 0x9000, 0x20000, 0x40150),
            (0x1000, 0x1000, 0x20000, 0x40150),
            (0x1000, 0x1fff0, 0x20000, 0x40150),
            (0x1000, 0x9000, 0x20010, 0x40150),
            (0x1000, 0x9000, 0x1fff8, 0x40150),
            (0x1000, 0x9000, 0x20000, 0x43000),
            (0x1000, u64::MAX, 0x20000, 0x40150),
        ] {
            assert!(matches!(
                check(info, rsdp, top, entry),
                Err(HandoffError::InvalidTarget)
            ));
        }
        let plan = check(0x1000, 0x9000, 0x20000, 0x40150).unwrap();
        assert_eq!((plan.entry, plan.stack_top), (0x40150, 0x20000));
        assert_eq!((plan.record, plan.rsdp), (0x1000, 0x9000));

        // The stack and record may use temporary pages, but ACPI never can.
        record.memory_map[0] = region(0x10000, 0x10000, memory_kind::RECLAIMABLE);
        record.memory_map[1] = region(0x1000, 0x7000, memory_kind::RECLAIMABLE);
        record.memory_map[2] = region(0x8000, 0x8000, memory_kind::RESERVED);
        let prepare = |r: &HandoffRecord, rsdp| {
            X86WarmHandoff::prepare(
                r,
                0x1000,
                rsdp,
                PhysicalRange::new(0x10000, 0x10000),
                0x40150,
            )
        };
        assert!(prepare(&record, 0x9000).is_ok());
        assert!(prepare(&record, 0x7000).is_err());
        // KIMAGE also projects to RECLAIMABLE but is not a transition lease.
        record.memory_map[1].kind = memory_kind::KIMAGE;
        assert!(prepare(&record, 0x9000).is_err());
    }
}
