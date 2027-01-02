use core::{alloc::Layout, ops::Range};

use kernutil::memory::{MemoryCache, MemoryDescriptor, MemoryMapping, MemoryType};
use num_align::NumAlign;
use page_table_generic::FrameAllocator;

use crate::{mem::page_size, smp::BootCpuLayout};

/// RAM 分配器的起始地址
static mut RAM_START: usize = 0;

/// RAM 分配器的结束地址
static mut RAM_END: usize = 0;

/// 当前分配位置
static mut RAM_CURRENT: usize = 0;

/// 简单的线性内存分配器
///
/// # Safety
/// 此函数仅应在单核环境下的早期启动阶段使用
pub unsafe fn alloc(layout: Layout) -> Option<usize> {
    let (start, end) = allocation_bounds(unsafe { RAM_CURRENT }, layout)?;

    if end > unsafe { RAM_END } {
        return None;
    }

    unsafe {
        RAM_CURRENT = end;
    }
    Some(start)
}

fn allocation_bounds(cursor: usize, layout: Layout) -> Option<(usize, usize)> {
    let start = cursor.checked_next_multiple_of(layout.align())?;
    Some((start, start.checked_add(layout.size())?))
}

/// Physical addresses reserved before starting allocation or installing mappings.
#[derive(Debug)]
pub(crate) struct BootAllocations {
    pub(crate) fdt: Option<Range<usize>>,
    pub(crate) percpu: Range<usize>,
    pub(crate) tables: Range<usize>,
    pub(crate) cpus: BootCpuLayout,
}

pub(crate) fn is_boot_ram(entry: &MemoryDescriptor) -> bool {
    entry.memory_type == MemoryType::Free
        && matches!(
            entry.mapping,
            MemoryMapping::Mapped {
                cache: MemoryCache::Normal,
                writable: true,
                ..
            }
        )
}

pub(crate) fn select_boot_allocations<D: core::borrow::Borrow<MemoryDescriptor>>(
    map: impl IntoIterator<Item = D>,
    excluded: &super::NoMapRegions,
    fdt: Option<Layout>,
    cpus: BootCpuLayout,
    mut fit: impl FnMut(BootAllocations) -> Result<BootAllocations, super::NoMapError>,
) -> Result<BootAllocations, super::NoMapError> {
    let page = crate::consts::PAGE_SIZE;
    let mut failure = super::NoMapError::Capacity;
    for candidate in map
        .into_iter()
        .filter(|entry| is_boot_ram(entry.borrow()))
        .filter_map(|entry| {
            let entry = entry.borrow();
            let limit = entry
                .physical_start
                .checked_add(entry.size_in_bytes)?
                .align_down(page);
            let mut cursor = initial_cursor(entry.physical_start).checked_next_multiple_of(page)?;
            let fdt = if let Some(layout) = fdt {
                let (start, end) = allocation_bounds(cursor, layout)?;
                cursor = end.checked_next_multiple_of(page)?;
                Some(start..end)
            } else {
                None
            };
            let (start, end) = allocation_bounds(cursor, cpus.layout)?;
            let table_start = end.checked_next_multiple_of(page)?;
            if table_start.checked_add(page)? > limit {
                return None;
            }
            // The first table frame is the root. Only that frame needs
            // to be addressable by the secondary startup trampoline.
            #[cfg(target_arch = "x86_64")]
            if cpus.count > 1 {
                crate::arch::power::ap_boot_cr3(table_start)?;
            }
            excluded.ensure_mappable(entry.physical_start..limit).ok()?;
            Some(BootAllocations {
                fdt,
                percpu: start..end,
                tables: table_start..limit,
                cpus,
            })
        })
    {
        // A later bank may avoid a mapping conflict or fit a larger table arena.
        match fit(candidate) {
            Ok(plan) => return Ok(plan),
            Err(error) => failure = error,
        }
    }
    Err(failure)
}

#[allow(dead_code)]
/// 获取当前分配位置
pub fn current() -> *mut u8 {
    unsafe { RAM_CURRENT as _ }
}

/// 初始化 RAM 分配器
pub fn init(range: Range<usize>) {
    println!("Initialize RAM allocator: {:#x?}", range);
    unsafe {
        RAM_START = range.start;
        RAM_END = range.end;
        RAM_CURRENT = initial_cursor(range.start);
    }
}

pub(crate) fn initial_cursor(start: usize) -> usize {
    start.max(0x40)
}

/// Returns the pages consumed from the preflighted page-table budget.
pub fn used_range() -> Range<usize> {
    // SAFETY: the boot CPU reads the cursor after it finishes allocating tables.
    let (start, cursor) = unsafe { (RAM_START, RAM_CURRENT) };
    let end = cursor
        .checked_next_multiple_of(page_size())
        .expect("the page-aligned table budget bounds the allocation cursor");
    start..end
}

#[derive(Clone, Copy)]
pub(crate) struct Ram;

impl FrameAllocator for Ram {
    fn alloc_frame(&self) -> Option<page_table_generic::PhysAddr> {
        unsafe {
            alloc(Layout::from_size_align_unchecked(page_size(), page_size())).map(|ptr| ptr.into())
        }
    }

    fn dealloc_frame(&self, _frame: page_table_generic::PhysAddr) {}

    fn phys_to_virt(&self, paddr: page_table_generic::PhysAddr) -> *mut u8 {
        super::phys_to_virt(paddr.as_usize())
    }
}
