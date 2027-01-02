//! Pure validation, conflict-free page staging, and indirection list planning
//! for Linux `kexec_load(2)` and `/proc/sys/kernel/kexec_load_disabled`.

use alloc::{collections::BTreeMap, vec::Vec};

use ax_memory_addr::PAGE_SIZE_4K;
use ax_plat::mem::{MemRegionFlags, PhysMemRegion};

/// Linux kexec indirection entry flags (`include/linux/kexec.h`).
const IND_DESTINATION: u64 = 1 << 0;
const IND_INDIRECTION: u64 = 1 << 1;
const IND_DONE: u64 = 1 << 2;
const IND_SOURCE: u64 = 1 << 3;

#[cfg(starry_kexec)]
const _: () = {
    assert!(IND_DESTINATION == someboot::kexec::IND_DESTINATION);
    assert!(IND_INDIRECTION == someboot::kexec::IND_INDIRECTION);
    assert!(IND_DONE == someboot::kexec::IND_DONE);
    assert!(IND_SOURCE == someboot::kexec::IND_SOURCE);
};

/// Maximum number of segments accepted by Linux `kexec_load(2)`.
pub(super) const KEXEC_SEGMENT_MAX: usize = 16;

/// Crash-kernel kexec flag (`include/uapi/linux/kexec.h`).
pub(super) const KEXEC_ON_CRASH: u64 = 0x0000_0001;
/// Reserved flag for `CONFIG_KEXEC_JUMP` (`include/uapi/linux/kexec.h`).
#[cfg(test)]
pub(super) const KEXEC_PRESERVE_CONTEXT: u64 = 0x0000_0002;
/// Crash-kernel ELF core header update flag.
pub(super) const KEXEC_UPDATE_ELFCOREHDR: u64 = 0x0000_0004;
/// Crash-kernel CPU/memory hotplug flag.
pub(super) const KEXEC_CRASH_HOTPLUG_SUPPORT: u64 = 0x0000_0008;
/// Upper 16 bits carrying the ELF machine number or `KEXEC_ARCH_DEFAULT`.
pub(super) const KEXEC_ARCH_MASK: u64 = 0xffff_0000;
/// Selects the running kernel's native architecture.
pub(super) const KEXEC_ARCH_DEFAULT: u64 = 0;
/// ELF machine ID for AArch64 (`EM_AARCH64 = 183`).
#[cfg(any(target_arch = "aarch64", test))]
pub(super) const KEXEC_ARCH_AARCH64: u64 = 183 << 16;
/// ELF machine ID for RISC-V (`EM_RISCV = 243`).
#[cfg(any(target_arch = "riscv64", test))]
pub(super) const KEXEC_ARCH_RISCV: u64 = 243 << 16;

/// Known crash-related flags rejected with `EOPNOTSUPP` (consistent with `kexec_file_load`).
const UNSUPPORTED_CRASH_FLAGS: u64 =
    KEXEC_ON_CRASH | KEXEC_UPDATE_ELFCOREHDR | KEXEC_CRASH_HOTPLUG_SUPPORT;
/// Legal non-architecture flag mask matching Linux with `CONFIG_KEXEC_JUMP=n`.
const KNOWN_NON_ARCH_FLAGS: u64 = UNSUPPORTED_CRASH_FLAGS;

/// Userspace `struct kexec_segment` layout on 64-bit Linux targets.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct KexecSegment {
    pub(super) buf: usize,
    pub(super) bufsz: usize,
    pub(super) mem: usize,
    pub(super) memsz: usize,
}

const _: () = assert!(core::mem::size_of::<KexecSegment>() == 32);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum LoadArgError {
    InvalidInput,
    Unsupported,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SegmentError {
    AddrNotAvailable,
    InvalidInput,
}

/// Validates `kexec_load(2)` flags, `nr_segments`, and architecture mask in
/// Linux 7.2.10 `kexec_load_check()` + `SYSCALL_DEFINE4(kexec_load)` order.
pub(super) fn validate_load_args(
    nr_segments: usize,
    flags: u64,
    native_arch_flag: u64,
) -> Result<(), LoadArgError> {
    let non_arch = flags & !KEXEC_ARCH_MASK;
    if non_arch & !KNOWN_NON_ARCH_FLAGS != 0 {
        return Err(LoadArgError::InvalidInput);
    }
    if nr_segments > KEXEC_SEGMENT_MAX {
        return Err(LoadArgError::InvalidInput);
    }
    let arch = flags & KEXEC_ARCH_MASK;
    if arch != KEXEC_ARCH_DEFAULT && arch != native_arch_flag {
        return Err(LoadArgError::InvalidInput);
    }
    if non_arch & UNSUPPORTED_CRASH_FLAGS != 0 {
        return Err(LoadArgError::Unsupported);
    }
    Ok(())
}

/// Extracts coalesced, sorted half-open `[start, end)` physical RAM intervals
/// that `kexec_load` may target.
///
/// Includes normal `FREE` System RAM as well as the outgoing kernel's own
/// `KERNEL_IMAGE`, `PER_CPU`, and `RECLAIMABLE` regions, while excluding MMIO
/// (`DEVICE`), unmapped/firmware-protected (`NO_MAP`), and opaque `RESERVED`
/// firmware regions.
pub(super) fn writable_ram_ranges(regions: &[PhysMemRegion]) -> Vec<(u64, u64)> {
    let mut intervals = Vec::new();
    for region in regions {
        if region.size == 0 {
            continue;
        }
        if region
            .flags
            .intersects(MemRegionFlags::DEVICE | MemRegionFlags::NO_MAP)
        {
            continue;
        }
        if !region.flags.intersects(
            MemRegionFlags::FREE
                | MemRegionFlags::KERNEL_IMAGE
                | MemRegionFlags::PER_CPU
                | MemRegionFlags::RECLAIMABLE,
        ) {
            continue;
        }
        let start = region.paddr.as_usize() as u64;
        let Some(end) = start.checked_add(region.size as u64) else {
            continue;
        };
        intervals.push((start, end));
    }
    intervals.sort_unstable_by_key(|&(start, _)| start);
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(intervals.len());
    for (start, end) in intervals {
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    merged
}

/// Returns true iff `[start, end)` is completely covered by `ram_ranges`.
pub(super) fn range_covered_by(ram_ranges: &[(u64, u64)], start: u64, end: u64) -> bool {
    if start == end {
        return true;
    }
    let mut cursor = start;
    for &(rstart, rend) in ram_ranges {
        if rend <= cursor {
            continue;
        }
        if rstart > cursor {
            return false;
        }
        if rend >= end {
            return true;
        }
        cursor = rend;
    }
    false
}

/// Validates segment alignment, destination RAM coverage, disjointness,
/// `bufsz <= memsz`, and the half-RAM total size cap in Linux 7.2.10
/// `sanity_check_segment_list()` order.
pub(super) fn validate_segments(
    segments: &[KexecSegment],
    ram_ranges: &[(u64, u64)],
    total_ram_pages: u64,
) -> Result<(), SegmentError> {
    let page_mask = (PAGE_SIZE_4K as u64) - 1;

    // Pass 1: destination address overflow, page alignment, and physical RAM bounds.
    for seg in segments {
        let mstart = seg.mem as u64;
        let memsz = seg.memsz as u64;
        let mend = mstart
            .checked_add(memsz)
            .ok_or(SegmentError::AddrNotAvailable)?;
        if (mstart & page_mask) != 0 || (mend & page_mask) != 0 {
            return Err(SegmentError::AddrNotAvailable);
        }
        if mend == u64::MAX {
            return Err(SegmentError::AddrNotAvailable);
        }
        if memsz != 0 && !range_covered_by(ram_ranges, mstart, mend) {
            return Err(SegmentError::AddrNotAvailable);
        }
    }

    // Pass 2: pairwise destination overlap.
    for (i, seg) in segments.iter().enumerate() {
        let mstart = seg.mem as u64;
        let mend = mstart + seg.memsz as u64;
        for prev in &segments[..i] {
            let pstart = prev.mem as u64;
            let pend = pstart + prev.memsz as u64;
            if mend > pstart && mstart < pend {
                return Err(SegmentError::InvalidInput);
            }
        }
    }

    // Pass 3: buffer size must not exceed destination memory size.
    for seg in segments {
        if seg.bufsz > seg.memsz {
            return Err(SegmentError::InvalidInput);
        }
    }

    // Pass 4: cap total staged memory at half of total system RAM.
    let half_ram = total_ram_pages / 2;
    let mut total_pages = 0u64;
    for seg in segments {
        let pages = (seg.memsz as u64).div_ceil(PAGE_SIZE_4K as u64);
        if pages > half_ram {
            return Err(SegmentError::InvalidInput);
        }
        total_pages = total_pages
            .checked_add(pages)
            .ok_or(SegmentError::InvalidInput)?;
    }
    if total_pages > half_ram {
        return Err(SegmentError::InvalidInput);
    }

    Ok(())
}

/// Returns true iff physical page `paddr` falls inside any segment destination.
pub(super) fn is_destination_page(segments: &[KexecSegment], paddr: u64) -> bool {
    segments.iter().any(|seg| {
        let start = seg.mem as u64;
        let end = start + seg.memsz as u64;
        seg.memsz != 0 && paddr >= start && paddr < end
    })
}

/// Abstract 4 KiB page handle used by the conflict-free staging algorithm so
/// the exact production planner can be verified deterministically on the host.
pub(super) trait StagingPage: Sized {
    fn paddr(&self) -> u64;
    fn as_bytes(&self) -> &[u8];
    fn as_bytes_mut(&mut self) -> &mut [u8];
}

/// Abstract 4 KiB zeroed page allocator for conflict-free staging.
pub(super) trait StagingPageAllocator {
    type Page: StagingPage;

    fn alloc_zeroed_page(&mut self) -> Option<Self::Page>;
}

/// Conflict-free staged segment pages, indirection descriptor pages, and
/// trampoline control page ready for handoff.
pub(super) struct StagedPlan<P: StagingPage> {
    /// All staged segment pages (both in-place and to-be-copied), retained until handoff.
    pub(super) segment_pages: Vec<P>,
    /// Descriptor pages forming the `IND_*` relocation stream (strictly outside all destinations).
    pub(super) indirection_pages: Vec<P>,
    /// Physical address of the first indirection page, or `0` when all pages landed in-place.
    pub(super) indirection_head: u64,
    /// Control page for the relocation trampoline (strictly outside all destinations).
    pub(super) control_page: P,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum StageError<E> {
    NoMemory,
    Fill(E),
}

const ENTRIES_PER_IND_PAGE: usize = PAGE_SIZE_4K / core::mem::size_of::<u64>();

/// Stages all segment pages, fills each page via `fill_page(seg_index, page_offset, dst_slice)`,
/// allocates a non-conflicting control page, and encodes the `IND_*` relocation stream.
///
/// Maintains Linux's conflict-free invariant:
/// - Every staged source page is either already at its own destination (`src == dst`,
///   omitted from the copy stream) or strictly disjoint from all destination segments.
/// - The control page and every indirection descriptor page are strictly disjoint from
///   all destination segments.
pub(super) fn stage_segments<A, E>(
    allocator: &mut A,
    segments: &[KexecSegment],
    mut fill_page: impl FnMut(usize, usize, &mut [u8]) -> Result<(), E>,
) -> Result<StagedPlan<A::Page>, StageError<E>>
where
    A: StagingPageAllocator,
{
    let mut parked_dests: BTreeMap<u64, A::Page> = BTreeMap::new();
    let mut segment_pages: Vec<A::Page> = Vec::new();
    // Maps destination physical address -> index into `segment_pages` for pages
    // that are NOT yet at their final destination.
    let mut pending_copies: BTreeMap<u64, usize> = BTreeMap::new();

    for (seg_idx, seg) in segments.iter().enumerate() {
        let mut offset = 0usize;
        while offset < seg.memsz {
            let dst_pa = seg.mem as u64 + offset as u64;
            let mut page = acquire_page_for_dest(
                allocator,
                segments,
                dst_pa,
                &mut parked_dests,
                &mut segment_pages,
                &mut pending_copies,
            )
            .ok_or(StageError::NoMemory)?;

            fill_page(seg_idx, offset, page.as_bytes_mut()).map_err(StageError::Fill)?;

            let idx = segment_pages.len();
            let src_pa = page.paddr();
            segment_pages.push(page);
            if src_pa != dst_pa {
                pending_copies.insert(dst_pa, idx);
            }
            offset += PAGE_SIZE_4K;
        }
    }

    // Allocate the control page and indirection descriptor pages while `parked_dests`
    // is still held so the allocator cannot hand those destination frames back.
    let control_page =
        alloc_non_dest_page(allocator, segments, &mut parked_dests).ok_or(StageError::NoMemory)?;

    let mut indirection_pages: Vec<A::Page> = Vec::new();
    let indirection_head = if pending_copies.is_empty() {
        0
    } else {
        encode_indirection_stream(
            allocator,
            segments,
            &mut parked_dests,
            &segment_pages,
            &pending_copies,
            &mut indirection_pages,
        )
        .ok_or(StageError::NoMemory)?
    };

    // Unused parked destination pages are returned to the allocator on drop here.
    drop(parked_dests);

    Ok(StagedPlan {
        segment_pages,
        indirection_pages,
        indirection_head,
        control_page,
    })
}

fn acquire_page_for_dest<A: StagingPageAllocator>(
    allocator: &mut A,
    segments: &[KexecSegment],
    dst_pa: u64,
    parked_dests: &mut BTreeMap<u64, A::Page>,
    segment_pages: &mut [A::Page],
    pending_copies: &mut BTreeMap<u64, usize>,
) -> Option<A::Page> {
    if let Some(page) = parked_dests.remove(&dst_pa) {
        return Some(page);
    }

    loop {
        let mut page = allocator.alloc_zeroed_page()?;
        let pa = page.paddr();
        if pa == dst_pa || !is_destination_page(segments, pa) {
            return Some(page);
        }

        // `pa` belongs to another destination slot. If that slot already has a
        // non-destination source page staged, move its contents into `pa`
        // (making that slot in-place) and reuse its old non-destination page.
        if let Some(existing_idx) = pending_copies.remove(&pa) {
            page.as_bytes_mut()
                .copy_from_slice(segment_pages[existing_idx].as_bytes());
            let mut freed_src = core::mem::replace(&mut segment_pages[existing_idx], page);
            freed_src.as_bytes_mut().fill(0);
            return Some(freed_src);
        }

        parked_dests.insert(pa, page);
    }
}

fn alloc_non_dest_page<A: StagingPageAllocator>(
    allocator: &mut A,
    segments: &[KexecSegment],
    parked_dests: &mut BTreeMap<u64, A::Page>,
) -> Option<A::Page> {
    loop {
        let page = allocator.alloc_zeroed_page()?;
        let pa = page.paddr();
        if !is_destination_page(segments, pa) {
            return Some(page);
        }
        parked_dests.insert(pa, page);
    }
}

fn encode_indirection_stream<A: StagingPageAllocator>(
    allocator: &mut A,
    segments: &[KexecSegment],
    parked_dests: &mut BTreeMap<u64, A::Page>,
    segment_pages: &[A::Page],
    pending_copies: &BTreeMap<u64, usize>,
    indirection_pages: &mut Vec<A::Page>,
) -> Option<u64> {
    let first = alloc_non_dest_page(allocator, segments, parked_dests)?;
    let head = first.paddr();
    indirection_pages.push(first);
    let mut slot = 0usize;

    let mut push_entry = |entry: u64,
                          allocator: &mut A,
                          parked_dests: &mut BTreeMap<u64, A::Page>,
                          indirection_pages: &mut Vec<A::Page>|
     -> Option<()> {
        // Reserve the final slot of each page for the `IND_INDIRECTION` link
        // unless we are writing the terminal `IND_DONE` entry itself.
        if slot == ENTRIES_PER_IND_PAGE - 1 && entry != IND_DONE {
            let next = alloc_non_dest_page(allocator, segments, parked_dests)?;
            let next_pa = next.paddr();
            write_u64(
                indirection_pages.last_mut().unwrap().as_bytes_mut(),
                slot,
                next_pa | IND_INDIRECTION,
            );
            indirection_pages.push(next);
            slot = 0;
        }
        write_u64(
            indirection_pages.last_mut().unwrap().as_bytes_mut(),
            slot,
            entry,
        );
        slot += 1;
        Some(())
    };

    let mut expected_dst: Option<u64> = None;
    for (&dst_pa, &page_idx) in pending_copies {
        if expected_dst != Some(dst_pa) {
            push_entry(
                dst_pa | IND_DESTINATION,
                allocator,
                parked_dests,
                indirection_pages,
            )?;
        }
        let src_pa = segment_pages[page_idx].paddr();
        push_entry(
            src_pa | IND_SOURCE,
            allocator,
            parked_dests,
            indirection_pages,
        )?;
        expected_dst = dst_pa.checked_add(PAGE_SIZE_4K as u64);
    }
    push_entry(IND_DONE, allocator, parked_dests, indirection_pages)?;
    Some(head)
}

fn write_u64(page: &mut [u8], index: usize, value: u64) {
    let offset = index * core::mem::size_of::<u64>();
    page[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

/// Parses a write to `/proc/sys/kernel/kexec_load_disabled`.
///
/// Mirrors Linux 7.2.10 `proc_dointvec_minmax` with `extra1 = SYSCTL_ONE` and
/// `extra2 = SYSCTL_ONE`: only decimal `1` (with optional ASCII whitespace and
/// optional NUL termination) is accepted; all other values return `Err(())`.
pub(crate) fn parse_load_disabled_write(input: &[u8]) -> Result<(), ()> {
    let bytes = input.split(|&b| b == 0).next().unwrap_or_default();
    let text = core::str::from_utf8(bytes).map_err(|_| ())?;
    let trimmed =
        text.trim_matches(|c: char| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c'));
    if trimmed.is_empty() || trimmed.starts_with('+') {
        return Err(());
    }
    let value: i32 = trimmed.parse().map_err(|_| ())?;
    if value == 1 { Ok(()) } else { Err(()) }
}

/// Exact size of a Flattened Device Tree header (`struct fdt_header`).
#[cfg(any(target_arch = "riscv64", test))]
pub(super) const FDT_HEADER_SIZE: usize = 40;

/// Checks the fixed 40-byte FDT header fields matching Linux `fdt_check_header()`.
#[cfg(any(target_arch = "riscv64", test))]
pub(super) fn is_valid_fdt_header(header: &[u8; FDT_HEADER_SIZE]) -> bool {
    const FDT_MAGIC: u32 = 0xd00d_feed;
    const FDT_FIRST_SUPPORTED_VERSION: u32 = 0x10;
    const FDT_LAST_SUPPORTED_VERSION: u32 = 0x11;
    let be_u32 = |offset: usize| {
        u32::from_be_bytes([
            header[offset],
            header[offset + 1],
            header[offset + 2],
            header[offset + 3],
        ])
    };
    let magic = be_u32(0);
    let totalsize = be_u32(4);
    let version = be_u32(20);
    let last_comp_version = be_u32(24);
    magic == FDT_MAGIC
        && totalsize >= FDT_HEADER_SIZE as u32
        && totalsize <= i32::MAX as u32
        && version >= FDT_FIRST_SUPPORTED_VERSION
        && last_comp_version <= FDT_LAST_SUPPORTED_VERSION
        && version >= last_comp_version
}

#[cfg(test)]
mod tests {
    use alloc::{collections::BTreeMap, vec, vec::Vec};

    use ax_plat::mem::PhysAddr;

    use super::*;

    struct FakePage {
        paddr: u64,
        data: Vec<u8>,
    }

    impl StagingPage for FakePage {
        fn paddr(&self) -> u64 {
            self.paddr
        }

        fn as_bytes(&self) -> &[u8] {
            &self.data
        }

        fn as_bytes_mut(&mut self) -> &mut [u8] {
            &mut self.data
        }
    }

    struct SequenceAllocator {
        next: Vec<u64>,
    }

    impl StagingPageAllocator for SequenceAllocator {
        type Page = FakePage;

        fn alloc_zeroed_page(&mut self) -> Option<Self::Page> {
            let paddr = self.next.pop()?;
            Some(FakePage {
                paddr,
                data: vec![0u8; PAGE_SIZE_4K],
            })
        }
    }

    #[test]
    fn load_args_validation_matches_linux_check_order() {
        assert_eq!(validate_load_args(0, 0, KEXEC_ARCH_RISCV), Ok(()));
        assert_eq!(
            validate_load_args(1, KEXEC_ARCH_RISCV, KEXEC_ARCH_RISCV),
            Ok(())
        );
        assert_eq!(
            validate_load_args(1, KEXEC_ARCH_AARCH64, KEXEC_ARCH_RISCV),
            Err(LoadArgError::InvalidInput)
        );
        assert_eq!(
            validate_load_args(KEXEC_SEGMENT_MAX + 1, 0, KEXEC_ARCH_RISCV),
            Err(LoadArgError::InvalidInput)
        );
        assert_eq!(
            validate_load_args(0, KEXEC_PRESERVE_CONTEXT, KEXEC_ARCH_RISCV),
            Err(LoadArgError::InvalidInput)
        );
        assert_eq!(
            validate_load_args(0, 0x100, KEXEC_ARCH_RISCV),
            Err(LoadArgError::InvalidInput)
        );
        // Unknown flag beats ON_CRASH; bad nr_segments beats ON_CRASH; bad arch beats ON_CRASH.
        assert_eq!(
            validate_load_args(0, KEXEC_ON_CRASH | 0x100, KEXEC_ARCH_RISCV),
            Err(LoadArgError::InvalidInput)
        );
        assert_eq!(
            validate_load_args(KEXEC_SEGMENT_MAX + 1, KEXEC_ON_CRASH, KEXEC_ARCH_RISCV),
            Err(LoadArgError::InvalidInput)
        );
        assert_eq!(
            validate_load_args(0, KEXEC_ON_CRASH | KEXEC_ARCH_AARCH64, KEXEC_ARCH_RISCV),
            Err(LoadArgError::InvalidInput)
        );
        assert_eq!(
            validate_load_args(0, KEXEC_ON_CRASH, KEXEC_ARCH_RISCV),
            Err(LoadArgError::Unsupported)
        );
    }

    #[test]
    fn segment_validation_enforces_ram_bounds_alignment_overlap_and_half_ram_cap() {
        let regions = [
            PhysMemRegion::new_mmio(0x0900_0000, 0x1000, "mmio"),
            PhysMemRegion {
                paddr: PhysAddr::from_usize(0x8000_0000),
                size: 0x0008_0000,
                flags: MemRegionFlags::RESERVED | MemRegionFlags::NO_MAP,
                name: "opensbi",
            },
            PhysMemRegion {
                paddr: PhysAddr::from_usize(0x8020_0000),
                size: 0x0020_0000,
                flags: MemRegionFlags::KERNEL_IMAGE
                    | MemRegionFlags::READ
                    | MemRegionFlags::WRITE
                    | MemRegionFlags::RESERVED,
                name: "kernel",
            },
            PhysMemRegion::new_ram(0x8040_0000, 0x00c0_0000, "free memory"),
        ];
        let ram = writable_ram_ranges(&regions);
        assert_eq!(ram, vec![(0x8020_0000, 0x8100_0000)]);
        let total_pages = (0x00e0_0000 / PAGE_SIZE_4K) as u64;

        // Valid segment spanning KIMAGE into FREE.
        let valid = [KexecSegment {
            buf: 0x1000,
            bufsz: 0x2000,
            mem: 0x803f_f000,
            memsz: 0x3000,
        }];
        assert_eq!(validate_segments(&valid, &ram, total_pages), Ok(()));

        // OpenSBI NO_MAP and MMIO are rejected with EADDRNOTAVAIL.
        for bad_mem in [0x0900_0000, 0x8000_0000, 0x8020_0001, 0x9000_0000] {
            let seg = [KexecSegment {
                buf: 0x1000,
                bufsz: 0,
                mem: bad_mem,
                memsz: 0x1000,
            }];
            assert_eq!(
                validate_segments(&seg, &ram, total_pages),
                Err(SegmentError::AddrNotAvailable)
            );
        }

        // Overlap returns EINVAL.
        let overlap = [
            KexecSegment {
                buf: 0,
                bufsz: 0,
                mem: 0x8040_0000,
                memsz: 0x2000,
            },
            KexecSegment {
                buf: 0,
                bufsz: 0,
                mem: 0x8040_1000,
                memsz: 0x1000,
            },
        ];
        assert_eq!(
            validate_segments(&overlap, &ram, total_pages),
            Err(SegmentError::InvalidInput)
        );

        // bufsz > memsz returns EINVAL.
        let bad_bufsz = [KexecSegment {
            buf: 0x1000,
            bufsz: 0x2000,
            mem: 0x8040_0000,
            memsz: 0x1000,
        }];
        assert_eq!(
            validate_segments(&bad_bufsz, &ram, total_pages),
            Err(SegmentError::InvalidInput)
        );

        // Exceeding half of RAM returns EINVAL.
        let too_big = [KexecSegment {
            buf: 0,
            bufsz: 0,
            mem: 0x8020_0000,
            memsz: ((total_pages / 2 + 1) as usize) * PAGE_SIZE_4K,
        }];
        assert_eq!(
            validate_segments(&too_big, &ram, total_pages),
            Err(SegmentError::InvalidInput)
        );
    }

    #[test]
    fn conflict_free_staging_preserves_invariant_and_simulates_relocation_across_ind_pages() {
        // Two segments totaling 600 pages (> 511 entries per indirection page)
        // with adversarial allocator returning destination frames in reverse order
        // (triggering both parking and retroactive in-place swap!).
        let segs = [
            KexecSegment {
                buf: 0x1000,
                bufsz: 4 * PAGE_SIZE_4K,
                mem: 0x8020_0000,
                memsz: 4 * PAGE_SIZE_4K,
            },
            KexecSegment {
                buf: 0x5000,
                bufsz: 520 * PAGE_SIZE_4K,
                mem: 0x8040_0000,
                memsz: 520 * PAGE_SIZE_4K,
            },
        ];

        // Sequence popped from the back:
        // First yield non-dest for dst0, then dst2 (parked), then dst0 (triggers
        // retroactive swap with dst0's staged non-dest page!), then a mix of
        // destination and non-destination frames.
        let mut addrs = Vec::new();
        for i in 0..1200u64 {
            addrs.push(0x9000_0000 + i * PAGE_SIZE_4K as u64);
        }
        // Push adversarial destination frames at the top of the stack (popped first).
        addrs.push(0x8020_0000); // dst0 returned AFTER dst0 was staged -> triggers swap!
        addrs.push(0x8020_2000); // dst2 returned early -> parked and reused later!
        addrs.push(0x90ff_0000); // non-dest used for dst0 initially

        let mut allocator = SequenceAllocator { next: addrs };
        let plan = stage_segments(&mut allocator, &segs, |seg_idx, offset, buf| {
            let tag = ((seg_idx as u64) << 32) | (offset as u64);
            buf[..8].copy_from_slice(&tag.to_le_bytes());
            Ok::<(), ()>(())
        })
        .unwrap();

        // Check invariants: control and all indirection pages are disjoint from destinations.
        assert!(!is_destination_page(&segs, plan.control_page.paddr()));
        assert!(plan.indirection_pages.len() >= 2);
        for ind in &plan.indirection_pages {
            assert!(!is_destination_page(&segs, ind.paddr()));
        }

        // Simulate physical RAM after in-place pages are already resident, then run
        // the exact IND_* state machine from `indirection_head`.
        let mut phys_mem: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
        for page in &plan.segment_pages {
            phys_mem.insert(page.paddr(), page.data.clone());
        }
        for page in &plan.indirection_pages {
            phys_mem.insert(page.paddr(), page.data.clone());
        }

        let mut ptr_page = plan.indirection_head;
        let mut slot = 0usize;
        let mut cur_dst = 0u64;
        loop {
            let raw = u64::from_le_bytes(
                phys_mem[&ptr_page][slot * 8..slot * 8 + 8]
                    .try_into()
                    .unwrap(),
            );
            slot += 1;
            if raw & IND_DESTINATION != 0 {
                cur_dst = raw & !0xfff;
            } else if raw & IND_INDIRECTION != 0 {
                ptr_page = raw & !0xfff;
                slot = 0;
            } else if raw & IND_DONE != 0 {
                break;
            } else if raw & IND_SOURCE != 0 {
                let src = raw & !0xfff;
                assert!(!is_destination_page(&segs, src));
                let copy = phys_mem[&src].clone();
                phys_mem.insert(cur_dst, copy);
                cur_dst += PAGE_SIZE_4K as u64;
            } else {
                panic!("unexpected indirection entry {raw:#x}");
            }
        }

        // Verify every destination page holds the exact tag written during staging.
        for (seg_idx, seg) in segs.iter().enumerate() {
            let mut offset = 0usize;
            while offset < seg.memsz {
                let dst_pa = seg.mem as u64 + offset as u64;
                let expected = ((seg_idx as u64) << 32) | (offset as u64);
                let actual = u64::from_le_bytes(phys_mem[&dst_pa][..8].try_into().unwrap());
                assert_eq!(actual, expected, "mismatch at {dst_pa:#x}");
                offset += PAGE_SIZE_4K;
            }
        }
    }

    #[test]
    fn parse_load_disabled_accepts_only_one() {
        for ok in [b"1".as_slice(), b"1\n", b"  1 \r\n", b"1\0trailing"] {
            assert_eq!(parse_load_disabled_write(ok), Ok(()));
        }
        for bad in [
            b"".as_slice(),
            b"\n",
            b"0",
            b"0\n",
            b"2",
            b"-1",
            b"+1",
            b"1x",
            b"abc",
        ] {
            assert_eq!(parse_load_disabled_write(bad), Err(()));
        }
    }

    #[test]
    fn fdt_header_probe_validates_magic_size_and_versions() {
        let mut header = [0u8; FDT_HEADER_SIZE];
        header[0..4].copy_from_slice(&0xd00d_feedu32.to_be_bytes());
        header[4..8].copy_from_slice(&4096u32.to_be_bytes());
        header[20..24].copy_from_slice(&17u32.to_be_bytes());
        header[24..28].copy_from_slice(&16u32.to_be_bytes());
        assert!(is_valid_fdt_header(&header));

        let mut bad_magic = header;
        bad_magic[0] = 0;
        assert!(!is_valid_fdt_header(&bad_magic));

        let mut too_small = header;
        too_small[4..8].copy_from_slice(&39u32.to_be_bytes());
        assert!(!is_valid_fdt_header(&too_small));

        let mut bad_ver = header;
        bad_ver[20..24].copy_from_slice(&15u32.to_be_bytes());
        assert!(!is_valid_fdt_header(&bad_ver));
    }
}
