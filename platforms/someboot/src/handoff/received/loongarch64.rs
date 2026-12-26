//! LoongArch consumption of the architecture-neutral handoff record.

use core::ops::Range;

use crate::{
    boot_cell::BootCell,
    boot_resources::{PhysicalRange, ResourceSnapshot},
    handoff::{
        HandoffError,
        protocol::{HandoffRecord, memory_kind},
    },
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

pub(crate) fn restore_inherited_memory_map() {
    let Some(payload) = inherited_payload() else {
        return;
    };
    #[cfg(feature = "boot-resources")]
    let retained = crate::boot_resources::retained_resources(payload.resource_slice().unwrap())
        .expect("incompatible receiver resources");
    #[cfg(not(feature = "boot-resources"))]
    let retained = [];
    restore_map(payload, &retained, crate::mem::kimage_range(), |desc| {
        add_memory_descriptor(desc).expect("failed to restore inherited map");
    })
    .expect("invalid inherited memory map");
}

fn restore_map(
    payload: &HandoffRecord,
    retained: &[ResourceSnapshot],
    image: Range<usize>,
    mut add: impl FnMut(MemoryDescriptor),
) -> Result<(), HandoffError> {
    // Validation proves the live allocation is BootData. Its alignment padding
    // may extend beyond the image loaded by the sender.
    let pages = PhysicalRange::new(image.start as u64, image.len() as u64);
    if !payload.image.contains(pages) {
        return Err(HandoffError::InvalidTarget);
    }
    let map = payload.receiver_map(retained)?;
    let start = image.start;
    let end = image.end;
    for region in &map.regions[..map.len] {
        let a = region.range.start as usize;
        let b = region.range.end().unwrap() as usize;
        let kind = decode_kind(region.kind);
        for (lo, hi) in [(a, b.min(start)), (a.max(end), b)] {
            if lo < hi {
                add(MemoryDescriptor::new_with_range(lo..hi, kind));
            }
        }
    }
    add(MemoryDescriptor::new_with_range(image, MemoryType::KImage));
    Ok(())
}

#[cfg(feature = "efi-handoff")]
fn encode_kind(kind: MemoryType) -> Result<u32, crate::handoff::HandoffError> {
    Ok(match kind {
        MemoryType::Free => memory_kind::FREE,
        MemoryType::Ram => memory_kind::RAM,
        MemoryType::KImage => memory_kind::KIMAGE,
        // The inherited wire format can retain runtime RAM as reserved
        // when its mapping uses the same policy as ordinary reservations.
        MemoryType::Reserved | MemoryType::FirmwareRuntime => memory_kind::RESERVED,
        MemoryType::Mmio => memory_kind::MMIO,
        MemoryType::PerCpuData => memory_kind::PER_CPU,
        MemoryType::BootData | MemoryType::ReclaimableInitramfs => memory_kind::BOOT_DATA,
        MemoryType::BootReclaimable => memory_kind::RECLAIMABLE,
    })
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

#[cfg(feature = "efi-handoff")]
fn current_map<const N: usize>()
-> Result<crate::handoff::memory::BootMap<N>, crate::handoff::HandoffError> {
    use crate::handoff::{memory::BootMap, protocol::MemoryRegion};
    let mut map = BootMap::<N>::new();
    let regions = crate::mem::memory_map();
    if regions.len() > map.regions.len() {
        return Err(crate::handoff::HandoffError::InvalidProtocol);
    }
    for (i, r) in regions.iter().enumerate() {
        use crate::mem::{MemoryCache, MemoryMapping};

        let kind = match (r.memory_type, r.mapping) {
            // LoongArch EFI runtime accesses these regions through DMWs.
            // The windows select the cache policy and have no per-page
            // write or execute permissions. Preserve the actual window and
            // reservation using the v4 record's existing kinds.
            (
                MemoryType::FirmwareRuntime,
                MemoryMapping::Mapped {
                    cache: MemoryCache::Normal,
                    ..
                },
            ) => memory_kind::RESERVED,
            (
                MemoryType::FirmwareRuntime,
                MemoryMapping::Mapped {
                    cache: MemoryCache::Device,
                    ..
                },
            ) => memory_kind::MMIO,
            (_, MemoryMapping::NoMap) => {
                // The receiver re-applies exclusions from the retained FDT.
                memory_kind::RESERVED
            }
            (kind, mapping) if mapping == kind.default_mapping() => encode_kind(kind)?,
            _ => return Err(crate::handoff::HandoffError::InvalidProtocol),
        };
        map.regions[i] = MemoryRegion {
            range: crate::boot_resources::PhysicalRange::new(
                r.physical_start as u64,
                r.size_in_bytes as u64,
            ),
            kind,
            reserved: 0,
        };
    }
    map.len = regions.len();
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        boot_resources::AllocationSnapshot,
        handoff::protocol::MemoryRegion,
        mem::{MemoryMap, insert_memory_descriptor},
    };

    #[test]
    fn inherited_map_claims_only_kernel_pages_inside_the_loaded_image() {
        let mut payload = HandoffRecord::empty();
        payload.image = PhysicalRange::new(0x20_0000, 0x4000);
        payload.caller_image = PhysicalRange::new(0x40_0000, 0x1000);
        payload.allocation_count = 1;
        payload.allocations[0] = AllocationSnapshot {
            resource_id: 1,
            range: PhysicalRange::new(0x20_0000, 0x20_0000),
        };
        payload.memory_map_len = 2;
        payload.memory_map[0] = MemoryRegion {
            range: payload.allocations[0].range,
            kind: memory_kind::BOOT_DATA,
            reserved: 0,
        };
        payload.memory_map[1] = MemoryRegion {
            range: payload.caller_image,
            kind: memory_kind::KIMAGE,
            reserved: 0,
        };
        payload.validate().unwrap();

        // The allocation's padding cannot cover a missing final image page.
        assert_eq!(
            restore_map(&payload, &[], 0x20_1000..0x20_5000, |_| {
                panic!("published an out-of-image range")
            }),
            Err(HandoffError::InvalidTarget)
        );

        let mut map = MemoryMap::new();
        restore_map(&payload, &[], 0x20_1000..0x20_4000, |desc| {
            insert_memory_descriptor(&mut map, desc).unwrap();
        })
        .unwrap();
        map.sort_unstable_by_key(|desc| desc.physical_start);
        assert_eq!(
            map.as_slice(),
            &[
                MemoryDescriptor::new_with_range(0x20_0000..0x20_1000, MemoryType::BootData),
                MemoryDescriptor::new_with_range(0x20_1000..0x20_4000, MemoryType::KImage),
                MemoryDescriptor::new_with_range(0x20_4000..0x40_0000, MemoryType::BootData),
                MemoryDescriptor::new_with_range(0x40_0000..0x40_1000, MemoryType::BootReclaimable),
            ]
        );
    }
}
