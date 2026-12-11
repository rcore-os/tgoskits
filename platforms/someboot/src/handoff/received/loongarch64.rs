//! LoongArch consumption of the architecture-neutral handoff record.
use crate::{
    boot_cell::BootCell,
    handoff::protocol::{HandoffRecord, memory_kind},
    mem::{MemoryDescriptor, MemoryType, add_memory_descriptor},
};
#[cfg(feature = "efi-handoff")]
static INHERITED_TABLE: BootCell<usize> = BootCell::new(0);
static SNAPSHOT: BootCell<Option<HandoffRecord>> = BootCell::new(None);

/// # Safety
/// Early boot only, before consumers or SMP. The record has been validated as
/// post-EBS. If publishing is enabled, its table slot must stay live for reuse.
pub(crate) unsafe fn remember_inherited_payload(payload: &HandoffRecord) {
    for resource in payload.resource_slice().expect("validated resource count") {
        assert!(
            resource.range.end().is_some_and(|end| end <= 1 << 48),
            "invalid LoongArch physical resource"
        );
    }
    // SAFETY: boot CPU only, and this destination is never written again.
    unsafe {
        crate::handoff::received::remember(payload.metadata());
        #[cfg(feature = "efi-handoff")]
        INHERITED_TABLE.update(|address| *address = core::ptr::from_ref(payload) as usize);
        SNAPSHOT.update(|snapshot| *snapshot = Some(*payload));
    }
}

#[cfg(feature = "efi-handoff")]
pub(crate) fn inherited_table() -> Option<usize> {
    let address = *INHERITED_TABLE;
    (address != 0).then_some(address)
}

pub(crate) fn inherited_payload() -> Option<&'static HandoffRecord> {
    SNAPSHOT.as_ref()
}

fn receiver_map(payload: &HandoffRecord) -> crate::handoff::memory::BootMap {
    #[cfg(feature = "boot-resources")]
    let retained = crate::boot_resources::retained_resources(payload.resource_slice().unwrap())
        .expect("incompatible receiver resources");
    #[cfg(not(feature = "boot-resources"))]
    let retained = [];
    payload
        .receiver_map(&retained)
        .expect("receiver memory map exceeds validated capacity")
}

pub(crate) fn restore_inherited_memory_map() {
    let Some(payload) = inherited_payload() else {
        return;
    };
    let map = receiver_map(payload);
    let image = crate::mem::kimage_range();
    let start = image.start;
    let end = image.end;
    for region in &map.regions[..map.len] {
        let a = region.range.start as usize;
        let b = region.range.end().unwrap() as usize;
        // The common early initializer inserts the target's actual KImage span.
        let ranges = if a < end && b > start {
            [(a, b.min(start)), (a.max(end), b)]
        } else {
            [(a, b), (0, 0)]
        };
        for (lo, hi) in ranges {
            if lo < hi {
                add_memory_descriptor(MemoryDescriptor::new_with_range(
                    lo..hi,
                    decode_kind(region.kind),
                ))
                .expect("failed to restore inherited map");
            }
        }
    }
}

/// Encodes one boot-map kind for the published record.
///
/// The version 4 wire format has no kind that tells a receiver to keep firmware
/// RAM unmapped. `ReservedNoMap` therefore reports a missing representation
/// instead of reusing `RESERVED`, which the receiver maps back into its kernel
/// address space.
pub(crate) fn encode_kind(kind: MemoryType) -> Option<u32> {
    match kind {
        MemoryType::Free => Some(memory_kind::FREE),
        MemoryType::Ram => Some(memory_kind::RAM),
        MemoryType::KImage => Some(memory_kind::KIMAGE),
        MemoryType::Reserved => Some(memory_kind::RESERVED),
        MemoryType::Mmio => Some(memory_kind::MMIO),
        MemoryType::PerCpuData => Some(memory_kind::PER_CPU),
        MemoryType::BootData => Some(memory_kind::BOOT_DATA),
        MemoryType::BootReclaimable => Some(memory_kind::RECLAIMABLE),
        MemoryType::ReservedNoMap => None,
    }
}
fn decode_kind(kind: u32) -> MemoryType {
    match kind {
        memory_kind::FREE => MemoryType::Free,
        memory_kind::RAM => MemoryType::Ram,
        memory_kind::KIMAGE => MemoryType::KImage,
        memory_kind::RESERVED => MemoryType::Reserved,
        memory_kind::MMIO => MemoryType::Mmio,
        memory_kind::PER_CPU => MemoryType::PerCpuData,
        memory_kind::BOOT_DATA => MemoryType::BootData,
        memory_kind::RECLAIMABLE => MemoryType::BootReclaimable,
        _ => unreachable!("validated boot memory kind"),
    }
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
    let Some(payload) = inherited_payload() else {
        return;
    };
    assert!(RECLAIMED.is_none(), "boot memory already completed");
    let mut next = crate::mem::MemoryMap::new();
    let mut reclaimed =
        [crate::handoff::ReclaimedMemory::EMPTY; crate::handoff::protocol::MAX_REGIONS];
    let mut reclaimed_count = 0;
    let mut ram = 0usize;
    let mut pools = 0usize;
    for region in crate::mem::memory_map() {
        let region = region.clone();
        if region.memory_type == MemoryType::BootReclaimable {
            let range = crate::boot_resources::PhysicalRange::new(
                region.physical_start as u64,
                region.size_in_bytes as u64,
            );
            let pool_bytes: u64 = payload
                .resource_slice()
                .unwrap()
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
        }
    }
    let mut completed = current_map::<512>().expect("receiver boot map capacity");
    completed.complete_takeover();
    for region in &completed.regions[..completed.len] {
        next.push(MemoryDescriptor::new_with_range(
            region.range.start as usize..region.range.end().unwrap() as usize,
            decode_kind(region.kind),
        ))
        .expect("boot memory map capacity");
    }
    crate::mem::replace_boot_map(next);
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

/// Export the frozen startup map plus ownership transfers completed afterward.
#[cfg(feature = "efi-handoff")]
pub(crate) fn export_map(
    reclaimed_archive: Option<crate::boot_resources::PhysicalRange>,
) -> Result<crate::handoff::memory::BootMap, crate::handoff::HandoffError> {
    let mut map = current_map()?;
    if let Some(range) = reclaimed_archive {
        map.reclaim_initramfs(crate::boot_payload::reclaimable_archive_pages(), range)?;
    }
    Ok(map)
}

pub(crate) fn reclaimed_memory() -> &'static [crate::handoff::ReclaimedMemory] {
    RECLAIMED
        .as_ref()
        .map_or(&[], |report| &report.ranges[..report.count])
}
pub(crate) fn takeover_completed() -> bool {
    RECLAIMED.is_some()
}

fn current_map<const N: usize>()
-> Result<crate::handoff::memory::BootMap<N>, crate::handoff::HandoffError> {
    use crate::handoff::{memory::BootMap, protocol::MemoryRegion};
    let mut map = BootMap::<N>::new();
    let regions = crate::mem::memory_map();
    if regions.len() > map.regions.len() {
        return Err(crate::handoff::HandoffError::InvalidProtocol);
    }
    for (i, r) in regions.iter().enumerate() {
        map.regions[i] = MemoryRegion {
            range: crate::boot_resources::PhysicalRange::new(
                r.physical_start as u64,
                r.size_in_bytes as u64,
            ),
            kind: encode_kind(r.memory_type)
                .ok_or(crate::handoff::HandoffError::UnrepresentableNoMap)?,
            reserved: 0,
        };
    }
    map.len = regions.len();
    Ok(map)
}
