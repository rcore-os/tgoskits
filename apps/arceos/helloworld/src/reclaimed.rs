//! End-to-end proof through the ordinary page allocator, not memory-map logs.
use core::num::NonZeroUsize;

use ax_alloc::{PageRequest, UsageKind};
use someboot::{boot_resources::PhysicalRange, handoff};

pub fn exercise() {
    let report = handoff::reclaimed_memory();
    assert!(handoff::takeover_completed());
    assert!(report.iter().map(|r| r.resource_bytes).sum::<u64>() > 256 * 1024 * 1024);
    let archive = ax_plat::boot::reclaimed_initramfs().expect("archive was consumed and returned");
    let previous_image = handoff::previous_image().expect("inherited caller image");
    let mut required: Vec<PhysicalRange> = report
        .iter()
        .filter(|r| r.range.len >= 64 * 1024)
        .map(|r| r.range)
        .collect();
    required.push(PhysicalRange::new(archive.start, archive.len));
    required.push(previous_image);
    // The host records both firmware-loader and OTA-loader locations from the
    // current machine boot. This also checks ancestors already marked Free in
    // the immediate caller's map, rather than testing only its latest image.
    for argument in ax_plat::boot::bootargs().unwrap_or("").split_whitespace() {
        if let Some(value) = argument.strip_prefix("reclaim-image=") {
            let (start, len) = value.split_once(':').expect("image range argument");
            let range = PhysicalRange::new(
                u64::from_str_radix(start, 16).unwrap(),
                u64::from_str_radix(len, 16).unwrap(),
            );
            assert!(range.valid());
            if !required.contains(&range) {
                required.push(range);
            }
        }
    }
    let mut hit = vec![false; required.len()];
    // Preallocate all bookkeeping before applying memory pressure. Large blocks
    // drain the bulk of RAM quickly; single pages then reach small sections.
    let page_budget = ax_plat::mem::memory_regions()
        .filter(|r| r.flags.contains(ax_plat::mem::MemRegionFlags::FREE))
        .map(|r| r.size / 4096)
        .sum::<usize>();
    let mut held = Vec::with_capacity(page_budget);
    let allocator = ax_alloc::global_allocator();
    for count in [512, 1] {
        let request = PageRequest::contiguous(
            NonZeroUsize::new(count).expect("this probe only requests non-empty blocks"),
            UsageKind::Global,
        );
        while !hit.iter().all(|v| *v) {
            let Ok(pages) = allocator.allocate_pages(request) else {
                break;
            };
            // The probe keeps the owner alive and reads the real block it was
            // served from instead of deriving addresses on its own.
            let segment = pages
                .contiguous_segment()
                .expect("a contiguous request is served by one real block");
            assert!(held.len() < held.capacity());
            held.push(pages);
            let physical = segment.physical_start.as_usize() as u64;
            let allocation = PhysicalRange::new(physical, (count * 4096) as u64);
            for (i, required) in required.iter().enumerate() {
                let start = physical.max(required.start).next_multiple_of(4096);
                let end = allocation.end().unwrap().min(required.end().unwrap());
                if !hit[i] && start.checked_add(4096).is_some_and(|v| v <= end) {
                    assert!(
                        ax_plat::mem::phys_ram_ranges().any(|(base, len)| {
                            (start as usize)
                                .checked_sub(base)
                                .and_then(|offset| offset.checked_add(4096))
                                .is_some_and(|end| end <= len)
                        }),
                        "reclaimed allocation is missing from the direct RAM ranges: {start:#x}"
                    );
                    let pointer = (segment.virtual_start.as_usize() + (start - physical) as usize)
                        as *mut u64;
                    // SAFETY: this ordinary allocation exclusively owns the
                    // selected complete page. It lies in a reclaimed range.
                    unsafe {
                        for word in 0..512 {
                            pointer
                                .add(word)
                                .write_volatile(start ^ word as u64 ^ 0xa5a5_5a5a);
                        }
                        for word in 0..512 {
                            assert_eq!(
                                pointer.add(word).read_volatile(),
                                start ^ word as u64 ^ 0xa5a5_5a5a
                            );
                        }
                    }
                    hit[i] = true;
                }
            }
        }
    }
    // Release every surviving owner before reporting, exactly like the raw
    // deallocation this probe used to run by hand, so the result is printed
    // without holding the drained RAM.
    held.clear();
    for (range, hit) in required.iter().zip(&hit) {
        assert!(
            *hit,
            "reclaimed range was unavailable to ordinary pages: {range:?}"
        );
        println!(
            "HANDOFF_RECLAIM_WRITE_READ {:#x}..{:#x}",
            range.start,
            range.end().unwrap()
        );
    }
    println!("HANDOFF_INITRAMFS_RECLAIM_PASSED bytes={}", archive.len);
    println!("HANDOFF_MEMORY_RECLAIM_PASSED ranges={}", required.len());
}
