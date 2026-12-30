//! Restore inherited ownership and release pages after the CPU switches context.
use crate::{
    boot_resources::{PhysicalRange, ResourceSnapshot},
    handoff::{
        ReclaimedMemory,
        protocol::{MAX_REGIONS, memory_kind},
    },
    mem::{MemoryDescriptor, MemoryType},
};

#[cfg(any(test, target_arch = "loongarch64"))]
pub(super) fn receiver_map_with_resources(
    payload: &crate::handoff::protocol::HandoffRecord,
    retained: &[ResourceSnapshot],
    image: core::ops::Range<usize>,
) -> Result<crate::handoff::memory::BootMap, crate::handoff::HandoffError> {
    // The live allocation can include padding beyond the image loaded by the sender.
    if !payload
        .image
        .contains(PhysicalRange::new(image.start as u64, image.len() as u64))
    {
        return Err(crate::handoff::HandoffError::InvalidTarget);
    }
    payload.receiver_map(retained)
}

pub(super) fn restore_regions(
    map: &crate::handoff::memory::BootMap,
    image: core::ops::Range<usize>,
    mut push: impl FnMut(MemoryDescriptor),
) {
    let start = image.start;
    let end = image.end;
    for region in &map.regions[..map.len] {
        let a = region.range.start as usize;
        let b = region.range.end().expect("validated boot memory range") as usize;
        // Keep the sender's allocation padding separate from the live image.
        let ranges = if a < end && b > start {
            [(a, b.min(start)), (a.max(end), b)]
        } else {
            [(a, b), (0, 0)]
        };
        for (lo, hi) in ranges {
            if lo < hi {
                push(MemoryDescriptor::new_with_range(
                    lo..hi,
                    memory_kind::decode(region.kind).expect("validated boot memory kind"),
                ));
            }
        }
    }
    // The boot planner requires complete coverage before reserving the image.
    push(MemoryDescriptor::new_with_range(image, MemoryType::KImage));
}

pub(super) struct TakeoverReport {
    pub(super) ranges: [ReclaimedMemory; MAX_REGIONS],
    pub(super) count: usize,
}

pub(super) fn take_pending<'a>(
    pending: &mut Option<&'a [ResourceSnapshot]>,
    completed: bool,
) -> Option<&'a [ResourceSnapshot]> {
    assert!(!completed, "boot memory already completed");
    pending.take()
}

pub(super) fn release(
    map: &mut [MemoryDescriptor],
    resources: &[ResourceSnapshot],
) -> TakeoverReport {
    let mut report = TakeoverReport {
        ranges: [ReclaimedMemory {
            range: PhysicalRange::new(0, 0),
            resource_bytes: 0,
        }; MAX_REGIONS],
        count: 0,
    };
    // Keep adjacent free banks separate so allocator metadata cannot absorb returned pages.
    for region in map
        .iter_mut()
        .filter(|r| r.memory_type == MemoryType::BootReclaimable)
    {
        let range = PhysicalRange::new(region.physical_start as u64, region.size_in_bytes as u64);
        let resource_bytes = resources
            .iter()
            .map(|r| {
                let lo = range.start.max(r.range.start);
                let hi = range.end().unwrap().min(r.range.end().unwrap());
                hi.saturating_sub(lo)
            })
            .sum();
        *report
            .ranges
            .get_mut(report.count)
            .expect("too many pending boot ranges") = ReclaimedMemory {
            range,
            resource_bytes,
        };
        report.count += 1;
        region.memory_type = MemoryType::Free;
        region.mapping = MemoryType::Free.default_mapping();
    }
    report
}

#[cfg(test)]
mod tests {
    use MemoryType::{
        BootData, BootReclaimable, Free, KImage, Mmio, ReclaimableInitramfs, Reserved,
    };

    use super::*;

    fn page(start: usize, kind: MemoryType) -> MemoryDescriptor {
        MemoryDescriptor::new_with_range(start..start + 4096, kind)
    }

    fn run_takeover(
        pending: &mut Option<&[ResourceSnapshot]>,
        report: &mut Option<TakeoverReport>,
        map: &mut [MemoryDescriptor],
    ) {
        if let Some(resources) = take_pending(pending, report.is_some()) {
            *report = Some(release(map, resources));
        }
    }

    #[test]
    fn cold_boot_leaves_memory_unpublished() {
        let mut pending = None;
        let mut report = None;
        run_takeover(&mut pending, &mut report, &mut []);
        assert!(report.is_none());
    }

    #[test]
    fn warm_boot_without_pools_or_pending_pages_completes() {
        let mut pending: Option<&[ResourceSnapshot]> = Some(&[]);
        let mut report = None;
        let mut map = [page(0x1000, BootData)];
        run_takeover(&mut pending, &mut report, &mut map);
        assert!(pending.is_none());
        assert_eq!(report.unwrap().count, 0);
        assert_eq!(map[0], page(0x1000, BootData));
    }

    #[test]
    #[should_panic(expected = "boot memory already completed")]
    fn completed_boot_rejects_a_second_takeover() {
        let mut pending: Option<&[ResourceSnapshot]> = Some(&[]);
        let mut report = None;
        run_takeover(&mut pending, &mut report, &mut []);
        run_takeover(&mut pending, &mut report, &mut []);
    }

    #[test]
    fn inherited_map_claims_only_kernel_pages_inside_the_loaded_image() {
        use crate::{
            boot_resources::AllocationSnapshot,
            handoff::{
                HandoffError,
                protocol::{HandoffRecord, MemoryRegion},
            },
            mem::{MemoryMap, insert_memory_descriptor},
        };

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
        assert!(matches!(
            receiver_map_with_resources(&payload, &[], 0x20_1000..0x20_5000),
            Err(HandoffError::InvalidTarget)
        ));

        let image = 0x20_1000..0x20_4000;
        let receiver = receiver_map_with_resources(&payload, &[], image.clone()).unwrap();
        let mut map = MemoryMap::new();
        restore_regions(&receiver, image, |desc| {
            insert_memory_descriptor(&mut map, desc).unwrap();
        });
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

    #[test]
    fn restore_claims_only_current_kernel_pages_and_preserves_archive() {
        use crate::handoff::{memory::BootMap, protocol::MemoryRegion};
        let map = BootMap::from_regions(&[
            MemoryRegion {
                range: PhysicalRange::new(0x1000, 0x4000),
                kind: memory_kind::BOOT_DATA,
                reserved: 0,
            },
            MemoryRegion {
                range: PhysicalRange::new(0x6000, 0x1000),
                kind: memory_kind::BOOT_DATA,
                reserved: 0,
            },
        ])
        .unwrap();
        let mut out = core::array::from_fn::<_, 4, _>(|_| page(0, Free));
        let mut slots = out.iter_mut();
        restore_regions(&map, 0x2000..0x4000, |desc| *slots.next().unwrap() = desc);
        assert!(slots.next().is_none());
        assert_eq!(
            out,
            [
                page(0x1000, BootData),
                page(0x4000, BootData),
                page(0x6000, BootData),
                MemoryDescriptor::new_with_range(0x2000..0x4000, KImage),
            ]
        );
    }

    #[test]
    fn empty_resources_preserve_free_boundaries_and_live_pages() {
        let kinds = [
            Free,
            Free,
            Free,
            Reserved,
            Mmio,
            KImage,
            BootData,
            ReclaimableInitramfs,
        ];
        let pages = || core::array::from_fn::<_, 8, _>(|i| page(i * 4096, kinds[i]));
        let mut map = pages();
        map[1] = page(4096, BootReclaimable);
        map[1].mapping = crate::mem::MemoryMapping::NoMap;
        let report = release(&mut map, &[]);
        assert_eq!(map, pages());
        assert_eq!(report.count, 1);
        assert_eq!(report.ranges[0].range, PhysicalRange::new(4096, 4096));
        assert_eq!(report.ranges[0].resource_bytes, 0);
    }

    #[test]
    fn accounts_for_single_and_spanning_pools() {
        let resources = [
            ResourceSnapshot {
                id: 1,
                range: PhysicalRange::new(0x1000, 0x2000),
                initialized: 0,
            },
            ResourceSnapshot {
                id: 2,
                range: PhysicalRange::new(0x3000, 0x4000),
                initialized: 0,
            },
        ];
        let mut map = [
            MemoryDescriptor::new_with_range(0x1000..0x4000, BootReclaimable),
            page(0x4000, BootData),
            MemoryDescriptor::new_with_range(0x5000..0x8000, BootReclaimable),
        ];
        let mut pending = Some(resources.as_slice());
        let mut report = None;
        run_takeover(&mut pending, &mut report, &mut map);
        assert!(pending.is_none());
        let report = report.unwrap();
        assert_eq!(report.count, 2);
        assert_eq!(report.ranges[0].resource_bytes, 0x3000);
        assert_eq!(report.ranges[1].resource_bytes, 0x2000);
        assert_eq!(map[1], page(0x4000, BootData));
    }

    #[test]
    fn takeover_fills_report_to_capacity() {
        let mut map: [_; MAX_REGIONS] = core::array::from_fn(|i| page(i * 4096, BootReclaimable));
        let mut pending: Option<&[ResourceSnapshot]> = Some(&[]);
        let mut report = None;
        run_takeover(&mut pending, &mut report, &mut map);
        assert!(pending.is_none());
        assert_eq!(report.unwrap().count, MAX_REGIONS);
        assert!(map.iter().all(|region| region.memory_type == Free));
    }

    #[test]
    fn takeover_preserves_retained_prefix_and_live_archive() {
        use crate::{
            boot_resources::AllocationSnapshot,
            handoff::protocol::{HandoffRecord, MemoryRegion},
        };

        let mut record = HandoffRecord::empty();
        record.image = PhysicalRange::new(0x1000, 4096);
        record.caller_image = PhysicalRange::new(0x2000, 4096);
        record.archive = PhysicalRange::new(0x8000, 4096);
        record.resources[0] = ResourceSnapshot {
            id: 1,
            range: PhysicalRange::new(0x4000, 0x2000),
            initialized: 0,
        };
        record.resources[1] = ResourceSnapshot {
            id: 2,
            range: PhysicalRange::new(0x8000, 0x3000),
            initialized: 0,
        };
        record.resource_count = 2;
        record.allocations[0] = AllocationSnapshot {
            resource_id: 3,
            range: record.image,
        };
        record.allocations[1] = AllocationSnapshot {
            resource_id: 2,
            range: record.archive,
        };
        record.allocation_count = 2;
        let region = |range, kind| MemoryRegion {
            range,
            kind,
            reserved: 0,
        };
        record.memory_map[0] = region(record.image, memory_kind::BOOT_DATA);
        record.memory_map[1] = region(record.caller_image, memory_kind::KIMAGE);
        record.memory_map[2] = region(record.resources[0].range, memory_kind::BOOT_DATA);
        record.memory_map[3] = region(record.resources[1].range, memory_kind::BOOT_DATA);
        record.memory_map_len = 4;
        record.validate().unwrap();

        let retained = [ResourceSnapshot {
            range: PhysicalRange::new(0x4000, 4096),
            ..record.resources[0]
        }];
        let receiver = record.receiver_map(&retained).unwrap();
        let mut map = core::array::from_fn::<_, 6, _>(|_| page(0, Free));
        let mut slots = map.iter_mut();
        restore_regions(&receiver, 0x1000..0x2000, |desc| {
            *slots.next().unwrap() = desc
        });
        assert!(slots.next().is_none());

        let mut pending = Some(record.resource_slice().unwrap());
        let mut report = None;
        run_takeover(&mut pending, &mut report, &mut map);
        assert!(pending.is_none());
        assert_eq!(
            map,
            [
                page(0x2000, Free),
                page(0x4000, BootData),
                page(0x5000, Free),
                page(0x8000, BootData),
                MemoryDescriptor::new_with_range(0x9000..0xb000, Free),
                page(0x1000, KImage),
            ]
        );
        let report = report.unwrap();
        assert_eq!(report.count, 3);
        assert_eq!(report.ranges[0].range, record.caller_image);
        assert_eq!(report.ranges[0].resource_bytes, 0);
        assert_eq!(report.ranges[1].range, PhysicalRange::new(0x5000, 4096));
        assert_eq!(report.ranges[1].resource_bytes, 4096);
        assert_eq!(report.ranges[2].range, PhysicalRange::new(0x9000, 0x2000));
        assert_eq!(report.ranges[2].resource_bytes, 0x2000);
    }

    #[test]
    #[should_panic(expected = "too many pending boot ranges")]
    fn rejects_report_overflow() {
        let mut map: [_; MAX_REGIONS + 1] =
            core::array::from_fn(|i| page(i * 4096, BootReclaimable));
        release(&mut map, &[]);
    }
}
