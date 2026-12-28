use ax_memory_addr::{MemoryAddr, PAGE_SIZE_4K, PhysAddr, VirtAddr, VirtAddrRange};
use ax_mm::paging::MappingFlags;

use crate::RuntimeResult;

/// Changes permissions for a published kernel mapping and synchronously
/// invalidates every CPU that can use the kernel page table.
pub fn protect_kernel_range(start: VirtAddr, size: usize, flags: MappingFlags) -> RuntimeResult {
    ax_mm::kernel_aspace()
        .lock()
        .protect(start, size, flags)
        .map_err(Into::into)
}

/// Maps one contiguous physical range into a caller-selected kernel VA.
pub fn map_kernel_range(
    start: VirtAddr,
    paddr: PhysAddr,
    size: usize,
    flags: MappingFlags,
) -> RuntimeResult {
    ax_mm::kernel_aspace()
        .lock()
        .map_linear(start, paddr, size, flags)
        .map_err(Into::into)
}

/// Allocates a free kernel VA range and anonymous backing frames atomically.
pub fn allocate_kernel_range(
    hint: VirtAddr,
    size: usize,
    flags: MappingFlags,
    populate: bool,
) -> RuntimeResult<VirtAddr> {
    if size == 0 || !size.is_multiple_of(PAGE_SIZE_4K) {
        return Err(
            ax_mm::MmError::InvalidInput("kernel allocation size is not page aligned").into(),
        );
    }
    let mut aspace = ax_mm::kernel_aspace().lock();
    let start = find_free_kernel_range(&mut aspace, hint, size)?;
    aspace.map_alloc(start, size, flags, populate)?;
    Ok(start)
}

/// Maps a list of physical pages into one contiguous kernel VA range.
///
/// A partial mapping is synchronously rolled back before an error is returned.
pub fn map_kernel_pages(
    hint: VirtAddr,
    pages: &[PhysAddr],
    flags: MappingFlags,
) -> RuntimeResult<VirtAddr> {
    let size = pages
        .len()
        .checked_mul(PAGE_SIZE_4K)
        .filter(|size| *size != 0)
        .ok_or(ax_mm::MmError::InvalidInput(
            "kernel page list is empty or overflows",
        ))?;
    if pages.iter().any(|page| !page.is_aligned_4k()) {
        return Err(
            ax_mm::MmError::InvalidInput("kernel page list contains an unaligned frame").into(),
        );
    }

    let mut aspace = ax_mm::kernel_aspace().lock();
    let start = find_free_kernel_range(&mut aspace, hint, size)?;
    aspace.map_linear_pages(start, pages, flags)?;
    Ok(start)
}

fn find_free_kernel_range(
    aspace: &mut ax_mm::AddrSpace,
    hint: VirtAddr,
    size: usize,
) -> RuntimeResult<VirtAddr> {
    let range = VirtAddrRange::new(aspace.base(), aspace.end());
    aspace
        .find_free_area(hint, size, range)
        .ok_or(ax_mm::MmError::NoMemory)
        .map_err(Into::into)
}

/// Removes a kernel mapping only after synchronous TLB confirmation.
pub fn unmap_kernel_range(start: VirtAddr, size: usize) -> RuntimeResult {
    ax_mm::kernel_aspace()
        .lock()
        .unmap(start, size)
        .map_err(Into::into)
}

/// Returns the flags and page size for a kernel mapping without exposing a
/// mutable page-table reference.
pub fn query_kernel_mapping(start: VirtAddr) -> RuntimeResult<(MappingFlags, usize)> {
    ax_mm::kernel_aspace()
        .lock()
        .mapping_attributes(start)
        .map_err(Into::into)
}

/// Handles one kernel page fault through the global address-space owner.
pub(crate) fn handle_kernel_page_fault(
    addr: VirtAddr,
    flags: ax_plat::arch::trap::PageFaultFlags,
) -> bool {
    ax_mm::kernel_aspace().lock().handle_page_fault(addr, flags)
}
