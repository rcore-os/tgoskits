//! Release pending pages only after the primary has replaced all inherited CPU state.
use crate::{boot_cell::BootCell, mem::MemoryType};

#[cfg(target_arch = "x86_64")]
static WARM: BootCell<bool> = BootCell::new(false);

/// # Safety
/// Only the single warm boot CPU may call this, once, after validating the
/// record and excluding inherited resource pools, before memory publication.
#[cfg(target_arch = "x86_64")]
pub(crate) unsafe fn mark_warm() {
    // SAFETY: exclusive early-boot access, no readers until complete_takeover.
    unsafe { WARM.update(|warm| *warm = true) };
}

struct TakeoverReport {
    ranges: [crate::handoff::ReclaimedMemory; crate::handoff::protocol::MAX_REGIONS],
    count: usize,
}

static RECLAIMED: BootCell<Option<TakeoverReport>> = BootCell::new(None);

/// # Safety
/// The primary CPU must complete takeover before publishing the memory map to
/// any concurrent readers. No earlier memory-map borrow may survive.
pub(crate) unsafe fn complete_takeover() {
    #[cfg(target_arch = "loongarch64")]
    let resources = {
        let Some(payload) = super::loongarch64::inherited_payload() else {
            return;
        };
        payload.resource_slice().expect("validated resource count")
    };
    #[cfg(target_arch = "x86_64")]
    let resources: &[crate::boot_resources::ResourceSnapshot] = {
        // Only a validated warm entry can publish a pending map on x86.
        // Cold boots never acquire a takeover report.
        if !*WARM {
            return;
        }
        &[]
    };
    assert!(RECLAIMED.is_none(), "boot memory already completed");
    let mut reclaimed =
        [crate::handoff::ReclaimedMemory::EMPTY; crate::handoff::protocol::MAX_REGIONS];
    let mut reclaimed_count = 0;
    let mut ram = 0usize;
    let mut pools = 0usize;
    // Preserve boundaries between returned pages and pre-existing free banks.
    // Otherwise a large bank's allocator metadata can absorb an entire small
    // returned range at the start of the combined bank.
    let release = |map: &mut crate::mem::MemoryMap| {
        for region in map
            .iter_mut()
            .filter(|region| region.memory_type == MemoryType::BootReclaimable)
        {
            let range = crate::boot_resources::PhysicalRange::new(
                region.physical_start as u64,
                region.size_in_bytes as u64,
            );
            let pool_bytes: u64 = resources
                .iter()
                .map(|r| {
                    let lo = range.start.max(r.range.start);
                    let hi = range.end().unwrap().min(r.range.end().unwrap());
                    hi.saturating_sub(lo)
                })
                .sum();
            // New boot allocations only replace Free, so cannot split these
            // old pending ranges. Keep an explicit bound if that rule changes.
            *reclaimed
                .get_mut(reclaimed_count)
                .expect("too many pending boot ranges") = crate::handoff::ReclaimedMemory {
                range,
                resource_bytes: pool_bytes,
            };
            reclaimed_count += 1;
            pools += pool_bytes as usize;
            ram += region.size_in_bytes - pool_bytes as usize;
            region.memory_type = MemoryType::Free;
            region.mapping = region.memory_type.default_mapping();
        }
    };
    // SAFETY: takeover is exclusive and precedes publication to the allocator.
    unsafe { crate::mem::update_boot_memory_map(release) };
    // SAFETY: the boot CPU publishes the completed report once before SMP.
    unsafe {
        RECLAIMED.update(|report| {
            *report = Some(TakeoverReport {
                ranges: reclaimed,
                count: reclaimed_count,
            });
        });
    }
    for record in &reclaimed[..reclaimed_count] {
        crate::console::_print(format_args!(
            "boot_memory_reclaimed {:#x}..{:#x} ram={} resources={}\n",
            record.range.start,
            record.range.end().unwrap(),
            record.range.len - record.resource_bytes,
            record.resource_bytes
        ));
    }
    crate::console::_print(format_args!(
        "boot_memory_takeover ram={ram} resources={pools}\n"
    ));
    for region in crate::mem::memory_map()
        .iter()
        .filter(|r| r.memory_type != MemoryType::Free)
    {
        crate::console::_print(format_args!(
            "boot_memory_retained {} {:#x}..{:#x}\n",
            region.memory_type,
            region.physical_start,
            region.physical_start + region.size_in_bytes
        ));
    }
}

pub(crate) fn reclaimed_memory() -> &'static [crate::handoff::ReclaimedMemory] {
    RECLAIMED
        .as_ref()
        .map_or(&[], |report| &report.ranges[..report.count])
}
pub(crate) fn takeover_completed() -> bool {
    RECLAIMED.is_some()
}
