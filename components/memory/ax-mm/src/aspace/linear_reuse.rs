//! Decide whether an overwrite can leave a live linear mapping untouched.

use ax_memory_addr::{MemoryAddr, PAGE_SIZE_4K, PhysAddr, VirtAddr, VirtAddrRange};
use ax_memory_set::MemorySet;

use super::{AddrSpace, linear_delta};
use crate::{
    MmError, MmResult,
    backend::Backend,
    paging::{MappingFlags, PagingError, PagingResult, normalized_leaf_flags},
};

impl AddrSpace {
    pub(super) fn covers_linear_mapping(
        &self,
        range: VirtAddrRange,
        paddr: PhysAddr,
        flags: MappingFlags,
    ) -> MmResult<bool> {
        // A partial unmap can leave the VMAs intact but remove some leaves.
        // Check both views under the same address-space lock.
        if !areas_cover_mapping(&self.areas, range, paddr, flags) {
            return Ok(false);
        }
        verify_leaves(
            range,
            paddr,
            |vaddr| self.pt.query(vaddr),
            |huge| normalized_leaf_flags(flags, huge),
        )
    }
}

fn areas_cover_mapping(
    areas: &MemorySet<Backend>,
    range: VirtAddrRange,
    start_paddr: PhysAddr,
    flags: MappingFlags,
) -> bool {
    let delta = range.start.as_usize() as i128 - start_paddr.as_usize() as i128;
    let mut covered = range.start;
    for area in areas.iter_overlapping(range) {
        if area.start() > covered || area.flags() != flags || linear_delta(area) != Some(delta) {
            return false;
        }
        covered = area.end();
    }
    covered >= range.end
}

/// A missing or mismatched leaf needs replacement. An unreadable hierarchy
/// must instead stop the operation before any live mapping is removed.
fn verify_leaves(
    range: VirtAddrRange,
    start_paddr: PhysAddr,
    query: impl Fn(VirtAddr) -> PagingResult<(PhysAddr, MappingFlags, usize)>,
    expected_flags: impl Fn(bool) -> MappingFlags,
) -> MmResult<bool> {
    let mut cursor = range.start;
    while cursor < range.end {
        let (paddr, flags, size) = match query(cursor) {
            Ok(leaf) => leaf,
            Err(PagingError::NotMapped) => return Ok(false),
            Err(PagingError::NoMemory) => return Err(MmError::NoMemory),
            Err(_) => return Err(MmError::BadState("linear page-table query failed")),
        };
        if size < PAGE_SIZE_4K || !size.is_power_of_two() {
            return Err(MmError::BadState("linear page-table leaf size is invalid"));
        }
        // A request may start inside a block. The next boundary is strictly
        // above the cursor for any nonzero power-of-two size unless it wraps.
        let leaf_end = cursor
            .align_down(size)
            .checked_add(size)
            .ok_or(MmError::BadState("linear page-table leaf overflows"))?;
        let expected_paddr =
            start_paddr
                .checked_add(cursor - range.start)
                .ok_or(MmError::BadState(
                    "linear mapping physical address overflows",
                ))?;
        if paddr != expected_paddr || flags != expected_flags(size > PAGE_SIZE_4K) {
            return Ok(false);
        }
        cursor = leaf_end;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use ax_memory_set::MemoryArea;

    use super::*;

    const VA: VirtAddr = VirtAddr::from_usize(0x1000_0000);
    const PA: PhysAddr = PhysAddr::from_usize(0x4000_0000);
    const RW: MappingFlags = MappingFlags::READ.union(MappingFlags::WRITE);

    #[test]
    fn metadata_requires_one_complete_linear_run() {
        let device = RW | MappingFlags::DEVICE;
        let range = VirtAddrRange::from_start_size(VA + PAGE_SIZE_4K, 3 * PAGE_SIZE_4K);
        let next = VA + 2 * PAGE_SIZE_4K;
        let tail = Backend::new_linear(next, PA + 2 * PAGE_SIZE_4K);
        let covers = |start, flags, backend| {
            let mut areas = MemorySet::new();
            areas
                .insert_prepared_area(MemoryArea::new(
                    VA,
                    2 * PAGE_SIZE_4K,
                    device,
                    Backend::new_boot_linear(VA, PA, None),
                ))
                .unwrap();
            areas
                .insert_prepared_area(MemoryArea::new(start, range.end - start, flags, backend))
                .unwrap();
            areas_cover_mapping(&areas, range, PA + PAGE_SIZE_4K, device)
        };

        assert!(covers(next, device, tail.clone()));
        assert!(!covers(next + PAGE_SIZE_4K, device, tail.clone()));
        assert!(!covers(next, device, Backend::new_linear(next, PA)));
        assert!(!covers(next, device, Backend::new_alloc(false)));
        assert!(!covers(next, device - MappingFlags::WRITE, tail.clone()));
        assert!(!covers(next, RW | MappingFlags::UNCACHED, tail));
    }

    #[test]
    fn leaf_scan_checks_the_page_after_a_partial_block() {
        const BLOCK: usize = 2 * 1024 * 1024;
        let range = VirtAddrRange::from_start_size(VA + PAGE_SIZE_4K, BLOCK);
        let start = PA + PAGE_SIZE_4K;
        let scan = |tail: PagingResult<_>| {
            verify_leaves(
                range,
                start,
                |addr| {
                    if addr == range.start {
                        Ok((start, RW, BLOCK))
                    } else if addr == VA + BLOCK {
                        tail.clone()
                    } else {
                        Err(PagingError::hierarchy_error("unexpected leaf address"))
                    }
                },
                |_| RW,
            )
        };

        assert_eq!(scan(Ok((PA + BLOCK, RW, PAGE_SIZE_4K))), Ok(true));
        assert_eq!(scan(Ok((PA, RW, PAGE_SIZE_4K))), Ok(false));
        assert_eq!(
            scan(Ok((PA + BLOCK, MappingFlags::READ, PAGE_SIZE_4K))),
            Ok(false)
        );
        assert_eq!(scan(Err(PagingError::NotMapped)), Ok(false));
        assert!(matches!(
            scan(Err(PagingError::hierarchy_error("malformed table"))),
            Err(MmError::BadState(_))
        ));
        assert!(matches!(
            scan(Ok((PA + BLOCK, RW, PAGE_SIZE_4K / 2))),
            Err(MmError::BadState(_))
        ));
    }
}
