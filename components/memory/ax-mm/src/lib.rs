//! [ArceOS](https://github.com/arceos-org/arceos) memory management module.

#![no_std]
#![feature(allocator_ext)]

#[macro_use]
extern crate log;
extern crate alloc;
#[cfg(test)]
extern crate std;

/// Kernel translation operations of the linked architecture backend.
pub use ax_plat::arch::paging::kernel_mmu as KernelMmu;

mod aspace;
mod backend;
pub mod cache;
mod dma_memory;
mod error;
mod kernel_alloc;
mod nc_extent;
mod nc_pool;
mod nc_provider;
pub mod paging;
mod shared_buffer;
mod tlb;

use ax_lazyinit::LazyInit;
use ax_memory_addr::{MemoryAddr, PAGE_SIZE_4K, PhysAddr, VirtAddr, VirtAddrRange};
use ax_plat::mem::{
    IomapAttrs, IomapDecision, IomapError, MemRegionFlags, PhysMemRegion, phys_to_virt,
};
use ax_sync::RawSpinLock;

#[cfg(feature = "copy")]
pub use self::aspace::RootEntryShare;
#[cfg(target_arch = "aarch64")]
pub use self::dma_memory::LoanablePages;
pub use self::{
    aspace::AddrSpace,
    dma_memory::{NonCacheablePages, NonCacheableStats, non_cacheable_stats},
    error::{MmError, MmResult},
    kernel_alloc::{
        KernelVirtualAllocation, KernelVirtualAllocationLayout, KernelVirtualQuarantineRetry,
        KernelVirtualReleaseError, retry_kernel_virtual_quarantines,
    },
    nc_pool::NonCacheableAllocation,
    nc_provider::{
        NonCacheableAllocationProvider, NonCacheableMemoryCapability, allocate_non_cacheable,
        install_non_cacheable_allocation_provider,
    },
    shared_buffer::{CpuSyncPhase, SharedBuffer},
};
use crate::paging::{
    MapConfig, MappingFlags, PageTable, PageTableRef, PagingAllocator, PagingError,
};

static KERNEL_ASPACE: LazyInit<RawSpinLock<AddrSpace>> = LazyInit::new();

fn reg_flag_to_map_flag(f: MemRegionFlags) -> MappingFlags {
    let mut ret = MappingFlags::empty();
    if f.contains(MemRegionFlags::READ) {
        ret |= MappingFlags::READ;
    }
    if f.contains(MemRegionFlags::WRITE) {
        ret |= MappingFlags::WRITE;
    }
    if f.contains(MemRegionFlags::EXECUTE) {
        ret |= MappingFlags::EXECUTE;
    }
    if f.contains(MemRegionFlags::DEVICE) {
        ret |= MappingFlags::DEVICE;
    }
    if f.contains(MemRegionFlags::UNCACHED) {
        ret |= MappingFlags::UNCACHED;
    }
    ret
}

/// Largest block descriptor allowed for one boot direct-map region.
///
/// Allocatable RAM on the AArch64 4 KiB granule must stay mappable at 2 MiB
/// granularity. A 1 GiB root leaf could not be replaced through a shared
/// child table on Sv39. Keep the same 2 MiB ceiling on MAE platforms.
fn boot_direct_map_max_leaf_size(flags: MemRegionFlags) -> Option<usize> {
    let supports_conversion = cfg!(target_arch = "aarch64")
        || (cfg!(target_arch = "riscv64") && ax_plat::mem::has_dma_cache_maintenance());
    if supports_conversion
        && flags.intersects(MemRegionFlags::FREE | MemRegionFlags::RECLAIMABLE)
        && <crate::paging::ArchPagingMeta as crate::paging::TableMeta>::PAGE_SIZE == PAGE_SIZE_4K
    {
        return Some(ax_memory_addr::PAGE_SIZE_2M);
    }
    None
}

#[cfg(feature = "copy")]
/// Creates a new address space for user processes.
pub fn new_user_aspace(base: VirtAddr, size: usize) -> MmResult<AddrSpace> {
    let mut aspace = AddrSpace::new_empty(base, size)?;
    if ax_plat::mem::user_aspace_needs_kernel_mappings() {
        // SAFETY: the global kernel address space outlives every user address
        // space, whose memory areas never cover the shared kernel range.
        unsafe { aspace.share_mappings_from(&kernel_aspace().lock_irqsave())? };
    }
    Ok(aspace)
}

/// Returns the aligned physical base and mapped length covering a whole region.
fn kernel_region_mapping(r: PhysMemRegion) -> MmResult<(PhysAddr, usize)> {
    let start_paddr = r.paddr.align_down_4k();
    let start = start_paddr.as_usize();
    if r.size == 0 {
        return Ok((start_paddr, 0));
    }
    let end = r
        .paddr
        .as_usize()
        .checked_add(r.size)
        .and_then(|end| end.checked_next_multiple_of(PAGE_SIZE_4K))
        .ok_or(MmError::InvalidInput(
            "kernel physical memory region overflows",
        ))?;
    let size = end.checked_sub(start).ok_or(MmError::InvalidInput(
        "kernel physical memory region is reversed",
    ))?;
    Ok((start_paddr, size))
}

/// Creates a new address space for kernel itself.
pub fn new_kernel_aspace() -> MmResult<AddrSpace> {
    let kernel = ax_plat::mem::virtual_address_space()
        .map_err(|_| MmError::Unsupported)?
        .kernel();
    let base = kernel.start;
    let size = kernel.size();
    // SAFETY: the architecture boot code installed this root before entering
    // Rust. It stays mapped for the lifetime of the kernel address space, and
    // initialization runs before concurrent page-table mutation begins.
    let boot_page_table = unsafe {
        PageTableRef::from_paddr(crate::KernelMmu::read_kernel_page_table(), PagingAllocator)
    };
    let mut aspace = AddrSpace::new_empty(base, size)?;
    for r in ax_plat::mem::memory_regions().filter(|r| !r.flags.contains(MemRegionFlags::NO_MAP)) {
        let (start_paddr, mapped_size) = kernel_region_mapping(r)?;
        let vaddr = phys_to_virt(start_paddr);

        // Some platforms provide a physical direct map outside the
        // page-table-backed kernel address space. Those ranges must not be
        // inserted into this address space because their low VA bits can alias
        // real page-table mappings such as vmap.
        if aspace.contains_range(vaddr, mapped_size) {
            aspace.map_boot_linear(
                vaddr,
                start_paddr,
                mapped_size,
                reg_flag_to_map_flag(r.flags),
                boot_direct_map_max_leaf_size(r.flags),
            )?;
        }
    }
    aspace
        .page_table_mut()
        .clone_missing_root_entries_from(&boot_page_table, base, size)
        .map_err(|err| match err {
            PagingError::NoMemory => MmError::NoMemory,
            _ => MmError::BadState("failed to clone boot page-table entries"),
        })?;
    if ax_plat::mem::user_aspace_needs_kernel_mappings() {
        // x86_64 and RISC-V process roots borrow the kernel half once. Keep
        // every top-level directory stable so later vmap/ioremap mutations are
        // made below shared directories, matching Linux's preallocated
        // vmalloc-directory invariant without a second address-space registry.
        aspace
            .page_table_mut()
            .preallocate_shared_root_entries(base, size)
            .map_err(|err| match err {
                PagingError::NoMemory => MmError::NoMemory,
                _ => MmError::BadState("failed to preallocate shared kernel root entries"),
            })?;
    }
    Ok(aspace)
}

/// Returns the globally unique kernel address space.
pub fn kernel_aspace() -> &'static RawSpinLock<AddrSpace> {
    &KERNEL_ASPACE
}

/// Returns whether the global kernel address space has been initialized.
///
/// The direct-map attribute switch has to know this before it takes the lock,
/// because locking an uninitialized [`LazyInit`] panics.
pub(crate) fn kernel_aspace_initialized() -> bool {
    KERNEL_ASPACE.is_inited()
}

fn kernel_page_table_root() -> PhysAddr {
    KERNEL_ASPACE.lock_irqsave().page_table_root()
}

/// Switches this CPU to the global kernel root and invalidates local translations.
///
/// # Safety
/// The kernel address space must be initialized. The caller must exclude
/// context switches and ensure all live code, stack and data remain mapped
/// across the switch, including until the local invalidation completes.
unsafe fn install_kernel_page_table() {
    let root = kernel_page_table_root();
    // SAFETY: the global address space retains the root for the kernel's
    // lifetime. The caller keeps the execution mappings valid across the
    // switch, and the local flush removes translations from the previous root.
    unsafe { crate::KernelMmu::write_kernel_page_table(root) };
    crate::KernelMmu::flush_tlb(None);
}

/// Initializes virtual memory management.
///
/// It mainly sets up the kernel virtual memory address space and recreate a
/// fine-grained kernel page table.
pub fn init_memory_management() {
    info!("Initialize virtual memory management...");

    let kernel_aspace = new_kernel_aspace().expect("failed to initialize kernel address space");
    debug!("kernel address space init OK: {kernel_aspace:#x?}");
    KERNEL_ASPACE.init_once(RawSpinLock::new_initialized(kernel_aspace));
    // SAFETY: before scheduler startup, the new kernel address space retains
    // the boot mappings needed by the primary CPU, including its stack.
    unsafe { install_kernel_page_table() };
}

/// Initializes kernel paging for secondary CPUs.
pub fn init_memory_management_secondary() {
    // SAFETY: the primary published the kernel mappings before starting this
    // CPU. Its boot stack and kernel code are mapped before scheduling starts.
    unsafe { install_kernel_page_table() };
}

/// Maps a physical memory region to virtual address space for device access.
pub fn iomap(addr: PhysAddr, size: usize) -> MmResult<VirtAddr> {
    if size == 0 {
        return Err(MmError::InvalidInput("mapping size is zero"));
    }
    addr.as_usize()
        .checked_add(size)
        .ok_or(MmError::InvalidInput("physical address range overflows"))?;
    match ax_plat::mem::prepare_iomap(addr, size, IomapAttrs::DEVICE).map_err(map_iomap_error)? {
        IomapDecision::Mapped(vaddr) => Ok(vaddr),
        IomapDecision::UseGeneric(paddr) => iomap_generic(paddr, size, MappingFlags::DEVICE),
    }
}

/// Maps CPU-owned shared RAM as Normal Write-Back memory.
///
/// This is intended for coherent shared-memory windows whose peers also use
/// cacheable Normal mappings. Device MMIO should continue to use [`iomap`].
pub fn iomap_cached(addr: PhysAddr, size: usize) -> MmResult<VirtAddr> {
    if size == 0 {
        return Err(MmError::InvalidInput("mapping size is zero"));
    }
    addr.as_usize()
        .checked_add(size)
        .ok_or(MmError::InvalidInput("physical address range overflows"))?;
    iomap_generic(addr, size, MappingFlags::empty())
}

/// Maps a physical memory region as Normal Non-cacheable memory.
///
/// This is intended for CPU-owned shared RAM, such as an inter-VM shared-memory
/// window. Device MMIO should continue to use [`iomap`].
pub fn iomap_uncached(addr: PhysAddr, size: usize) -> MmResult<VirtAddr> {
    if size == 0 {
        return Err(MmError::InvalidInput("mapping size is zero"));
    }
    addr.as_usize()
        .checked_add(size)
        .ok_or(MmError::InvalidInput("physical address range overflows"))?;
    iomap_generic(addr, size, MappingFlags::UNCACHED)
}

fn map_iomap_error(err: IomapError) -> MmError {
    match err {
        IomapError::InvalidInput => MmError::InvalidInput("platform I/O mapping request"),
        IomapError::Unsupported => MmError::Unsupported,
    }
}

fn checked_align_up_4k(addr: usize) -> MmResult<PhysAddr> {
    let aligned = addr
        .checked_add(PAGE_SIZE_4K - 1)
        .ok_or(MmError::InvalidInput("aligned physical address overflows"))?
        & !(PAGE_SIZE_4K - 1);
    Ok(PhysAddr::from_usize(aligned))
}

fn iomap_generic(addr: PhysAddr, size: usize, mem_flags: MappingFlags) -> MmResult<VirtAddr> {
    let end = addr
        .as_usize()
        .checked_add(size)
        .ok_or(MmError::InvalidInput("physical address range overflows"))?;
    let virt = phys_to_virt(addr);

    let virt_aligned = virt.align_down_4k();
    let addr_aligned = addr.align_down_4k();
    let size_aligned = checked_align_up_4k(end)? - addr_aligned;
    let offset = addr - addr_aligned;

    let flags = mem_flags | MappingFlags::READ | MappingFlags::WRITE;
    let mut tb = kernel_aspace().lock_irqsave();

    let mapped = if tb.contains_range(virt_aligned, size_aligned) {
        match tb.map_linear(virt_aligned, addr_aligned, size_aligned, flags) {
            Err(MmError::AlreadyExists) => {
                tb.map_linear_overwrite(virt_aligned, addr_aligned, size_aligned, flags)?;
            }
            Err(e) => {
                return Err(e);
            }
            Ok(_) => {}
        }
        virt_aligned
    } else {
        // On platforms where `phys_to_virt()` is a hardware direct map outside
        // the page-table-backed kernel address space, allocate a separate
        // kernel VA and map the device with PTE attributes.
        let range = VirtAddrRange::new(tb.base(), tb.end());
        let mapped = tb
            .find_free_area(tb.base(), size_aligned, range)
            .ok_or(MmError::NoMemory)?;
        tb.map_linear(mapped, addr_aligned, size_aligned, flags)?;
        mapped
    };

    Ok(mapped + offset)
}

/// Visits the active kernel table's physical frames under its IRQ-safe lock.
/// Returns `BadState` if hardware has switched to a different root. The callback
/// must not allocate, sleep, or acquire the kernel address-space lock again.
pub fn visit_active_table_frames<E>(
    visit: impl FnMut(PhysAddr, usize) -> Result<(), E>,
) -> Result<Result<(), E>, MmError> {
    let aspace = kernel_aspace().lock_irqsave();
    if aspace.page_table_root() != crate::KernelMmu::read_kernel_page_table() {
        return Err(MmError::BadState("active kernel page-table root differs"));
    }
    Ok(aspace.visit_table_frames(visit))
}

/// Private page-table frames for the last execution context of this kernel.
/// Leaf storage is borrowed: only mappings kept alive by the caller may be used.
pub struct HandoffPageTable(PageTable);

impl HandoffPageTable {
    /// Copies the kernel mappings without sharing intermediate frames.
    ///
    /// Workers draining devices can still change the live table after this
    /// returns. On a unified root the trampoline also needs an identity
    /// translation; split-root callers install their own low-half table
    /// separately.
    pub fn prepare(trampoline: PhysAddr) -> MmResult<Self> {
        let mut table = PageTable::new(PagingAllocator).map_err(|_| MmError::NoMemory)?;
        {
            let mut kernel = kernel_aspace().lock_irqsave();
            let (base, size) = (kernel.base(), kernel.size());
            table
                .clone_missing_root_entries_from(kernel.page_table_mut(), base, size)
                .map_err(|error| match error {
                    PagingError::NoMemory => MmError::NoMemory,
                    _ => MmError::BadState("cannot copy terminal kernel mappings"),
                })?;
        }
        if ax_plat::mem::user_aspace_needs_kernel_mappings() {
            let vaddr = VirtAddr::from_usize(trampoline.as_usize());
            let rx = MappingFlags::READ | MappingFlags::EXECUTE;
            let mapping_error = |error| match error {
                PagingError::NoMemory => MmError::NoMemory,
                _ => MmError::BadState("cannot map terminal trampoline"),
            };
            // A low identity-mapped kernel already maps the allocation as data.
            // Split only the private copy; never make adjacent data executable.
            loop {
                match table.query(vaddr) {
                    Ok((frame, ..)) if frame != trampoline => {
                        return Err(MmError::BadState(
                            "terminal trampoline aliases kernel mapping",
                        ));
                    }
                    Ok((_, _, PAGE_SIZE_4K)) => {
                        table.protect_page(vaddr, rx).map_err(mapping_error)?;
                        break;
                    }
                    Ok(_) => {
                        table.split_huge_page(vaddr).map_err(mapping_error)?;
                    }
                    Err(PagingError::NotMapped) => {
                        table
                            .map(&MapConfig {
                                vaddr,
                                paddr: trampoline,
                                size: PAGE_SIZE_4K,
                                pte: rx,
                                allow_huge: false,
                                flush: false,
                            })
                            .map_err(mapping_error)?;
                        break;
                    }
                    Err(error) => return Err(mapping_error(error)),
                }
            }
        }
        Ok(Self(table))
    }

    /// Visits exactly the root and intermediate frames that `install` retains.
    pub fn visit_table_frames<E>(
        &self,
        visit: impl FnMut(PhysAddr, usize) -> Result<(), E>,
    ) -> Result<(), E> {
        self.0.visit_table_frames(visit)
    }

    /// Transfers ownership of the active table frames to the receiving kernel.
    ///
    /// # Safety
    /// Only the last CPU may install this table, with IRQs and preemption off.
    /// All mappings used until transfer (including the executing stack) must
    /// remain valid from preparation through entry. Do not resume the runtime.
    pub unsafe fn install(self) {
        let root = self.0.root_paddr();
        core::mem::forget(self);
        // SAFETY: the caller guarantees live execution mappings and exclusive
        // CPU access. The table cannot be freed by the outgoing kernel.
        unsafe { KernelMmu::write_kernel_page_table(root) };
        KernelMmu::flush_tlb(None);
    }
}

/// Builds a dedicated low-half page table that maps one trampoline page at its
/// physical address.
///
/// The kernel address space already owns unrelated vmap allocations in the
/// low half, so mapping the trampoline into the kernel root can conflict. The
/// returned root is installed into TTBR0 only at the terminal handoff. Its
/// page-table frames stay allocated until the old image stops executing.
#[cfg(target_arch = "aarch64")]
pub struct KexecIdentityPage {
    aspace: AddrSpace,
}

#[cfg(target_arch = "aarch64")]
impl KexecIdentityPage {
    /// Returns the root installed into TTBR0 only at the terminal handoff.
    pub fn root(&self) -> PhysAddr {
        self.aspace.page_table_root()
    }

    /// Visits the page-table frames owned by this table so the receiver can
    /// reclaim them after the old image stops executing.
    pub fn visit_table_frames<E>(
        &self,
        visit: impl FnMut(PhysAddr, usize) -> Result<(), E>,
    ) -> Result<(), E> {
        self.aspace.visit_table_frames(visit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_region_mapping_covers_unaligned_tail_page() {
        let region = PhysMemRegion::new_ram(0x1000_0100, 0x1000, "test");
        let (start, size) = kernel_region_mapping(region).unwrap();
        assert_eq!(start, PhysAddr::from_usize(0x1000_0000));
        assert_eq!(start.as_usize() + size, 0x1000_2000);
        assert!(start.as_usize() + size >= region.paddr.as_usize() + region.size);
    }

    #[test]
    fn kernel_region_mapping_keeps_aligned_bounds() {
        let region = PhysMemRegion::new_ram(0x1000_0000, 0x2000, "test");
        let (start, size) = kernel_region_mapping(region).unwrap();
        assert_eq!(start, PhysAddr::from_usize(0x1000_0000));
        assert_eq!(size, 0x2000);
    }

    #[test]
    fn kernel_region_mapping_rejects_overflow() {
        let add_overflow = PhysMemRegion::new_ram(usize::MAX, 1, "add");
        assert_eq!(
            kernel_region_mapping(add_overflow),
            Err(MmError::InvalidInput(
                "kernel physical memory region overflows"
            ))
        );
        let align_overflow = PhysMemRegion::new_ram(usize::MAX & !(PAGE_SIZE_4K - 1), 1, "align");
        assert_eq!(
            kernel_region_mapping(align_overflow),
            Err(MmError::InvalidInput(
                "kernel physical memory region overflows"
            ))
        );
    }
}

#[cfg(target_arch = "aarch64")]
pub fn prepare_kexec_identity_page(paddr: PhysAddr) -> MmResult<KexecIdentityPage> {
    let page = paddr.align_down_4k();
    let vaddr = VirtAddr::from_usize(page.as_usize());
    let mut aspace = AddrSpace::new_empty(vaddr, PAGE_SIZE_4K)?;
    aspace.map_linear(
        vaddr,
        page,
        PAGE_SIZE_4K,
        MappingFlags::READ | MappingFlags::EXECUTE,
    )?;
    Ok(KexecIdentityPage { aspace })
}
