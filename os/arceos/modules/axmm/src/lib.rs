//! [ArceOS](https://github.com/arceos-org/arceos) memory management module.

#![no_std]

#[macro_use]
extern crate log;
extern crate alloc;
#[cfg(test)]
extern crate std;

mod aspace;
mod backend;
mod error;
mod kernel_alloc;
mod tlb;

use ax_hal::{
    mem::{IomapAttrs, IomapDecision, IomapError, MemRegionFlags, phys_to_virt},
    paging::{MapConfig, MappingFlags, PageTableRef, PagingAllocator, PagingError},
};
use ax_lazyinit::LazyInit;
use ax_memory_addr::{MemoryAddr, PAGE_SIZE_4K, PhysAddr, VirtAddr, VirtAddrRange};
use ax_sync::RawSpinLock;

#[cfg(feature = "copy")]
pub use self::aspace::RootEntryShare;
pub use self::{
    aspace::AddrSpace,
    error::{MmError, MmResult},
    kernel_alloc::{
        KernelVirtualAllocation, KernelVirtualAllocationLayout, KernelVirtualQuarantineRetry,
        KernelVirtualReleaseError, retry_kernel_virtual_quarantines,
    },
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

#[cfg(feature = "copy")]
/// Creates a new address space for user processes.
pub fn new_user_aspace(base: VirtAddr, size: usize) -> MmResult<AddrSpace> {
    let mut aspace = AddrSpace::new_empty(base, size)?;
    if ax_hal::mem::user_aspace_needs_kernel_mappings() {
        // SAFETY: the global kernel address space outlives every user address
        // space, whose memory areas never cover the shared kernel range.
        unsafe { aspace.share_mappings_from(&kernel_aspace().lock_irqsave())? };
    }
    Ok(aspace)
}

/// Creates a new address space for kernel itself.
pub fn new_kernel_aspace() -> MmResult<AddrSpace> {
    let kernel = ax_hal::mem::virtual_address_space()
        .map_err(|_| MmError::Unsupported)?
        .kernel();
    let base = kernel.start;
    let size = kernel.size();
    // SAFETY: the architecture boot code installed this root before entering
    // Rust. It stays mapped for the lifetime of the kernel address space, and
    // initialization runs before concurrent page-table mutation begins.
    let boot_page_table = unsafe {
        PageTableRef::from_paddr(ax_hal::KernelMmu::read_kernel_page_table(), PagingAllocator)
    };
    let mut aspace = AddrSpace::new_empty(base, size)?;
    for r in ax_hal::mem::memory_regions() {
        // mapped range should contain the whole region if it is not aligned.
        let start = r.paddr.align_down_4k();
        let end = (r.paddr + r.size).align_up_4k();
        let vaddr = phys_to_virt(start);
        let size = end - start;

        // Some platforms provide a physical direct map outside the
        // page-table-backed kernel address space. Those ranges must not be
        // inserted into this address space because their low VA bits can alias
        // real page-table mappings such as vmap.
        if aspace.contains_range(vaddr, size) {
            aspace.map_boot_linear(vaddr, start, size, reg_flag_to_map_flag(r.flags))?;
        }
    }
    aspace
        .page_table_mut()
        .clone_missing_root_entries_from(&boot_page_table, base, size)
        .map_err(|err| match err {
            PagingError::NoMemory => MmError::NoMemory,
            _ => MmError::BadState("failed to clone boot page-table entries"),
        })?;
    if ax_hal::mem::user_aspace_needs_kernel_mappings() {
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

fn kernel_page_table_root() -> PhysAddr {
    KERNEL_ASPACE.lock_irqsave().page_table_root()
}

/// Initializes virtual memory management.
///
/// It mainly sets up the kernel virtual memory address space and recreate a
/// fine-grained kernel page table.
pub fn init_memory_management() {
    info!("Initialize virtual memory management...");

    let kernel_aspace = new_kernel_aspace().expect("failed to initialize kernel address space");
    debug!("kernel address space init OK: {kernel_aspace:#x?}");
    KERNEL_ASPACE.init_once(RawSpinLock::new(kernel_aspace));
    unsafe {
        ax_hal::KernelMmu::write_kernel_page_table(kernel_page_table_root());
        ax_hal::KernelMmu::flush_tlb(None);
    }
}

/// Initializes kernel paging for secondary CPUs.
pub fn init_memory_management_secondary() {
    unsafe {
        ax_hal::KernelMmu::write_kernel_page_table(kernel_page_table_root());
        ax_hal::KernelMmu::flush_tlb(None);
    }
}

/// Maps a physical memory region to virtual address space for device access.
pub fn iomap(addr: PhysAddr, size: usize) -> MmResult<VirtAddr> {
    if size == 0 {
        return Err(MmError::InvalidInput("mapping size is zero"));
    }
    addr.as_usize()
        .checked_add(size)
        .ok_or(MmError::InvalidInput("physical address range overflows"))?;
    match ax_hal::mem::prepare_iomap(addr, size, IomapAttrs::DEVICE).map_err(map_iomap_error)? {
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
        // Boot and platform code can install an identical linear mapping
        // before this intent-level request. Replacing it would temporarily
        // remove a live MMIO route while the address-space lock is held.
        if tb.translate(virt_aligned).ok() == Some(addr_aligned)
            && tb
                .mapping_flags(virt_aligned)
                .is_ok_and(|mapped| mapped.contains(flags))
        {
            return Ok(virt);
        }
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
    if aspace.page_table_root() != ax_hal::KernelMmu::read_kernel_page_table() {
        return Err(MmError::BadState("active kernel page-table root differs"));
    }
    Ok(aspace.visit_table_frames(visit))
}

/// Counts the coalesced runs of the kernel address space's page-table frames
/// under its lock. Adjacent or overlapping frames merge exactly like the
/// commit snapshot's `protect`, so the count predicts the sealed range count.
pub fn kernel_table_frame_runs() -> usize {
    let aspace = kernel_aspace().lock_irqsave();
    let mut frames = alloc::vec::Vec::new();
    let _ = aspace.visit_table_frames(|frame, bytes| {
        frames.push((frame.as_usize(), bytes));
        Ok::<(), ()>(())
    });
    frames.sort_unstable();
    let mut runs = 0usize;
    let mut end = 0usize;
    for (start, bytes) in frames {
        if runs == 0 || start > end {
            runs += 1;
        }
        end = end.max(start.saturating_add(bytes));
    }
    runs
}

/// Maps one physical page at its own address in the kernel page table and
/// returns the owner that rolls the mapping back on drop.
///
/// Used by the terminal kexec handoff: the trampoline must execute at a
/// physical PC while translation is still enabled, then disable it in place.
/// The mutation runs under the kernel address-space lock, serializing with
/// every other kernel table mutation (`PageTableRef`'s mutable-access
/// contract); candidates that fail, are replaced or unload drop the owner and
/// the mapping disappears with a TLB invalidation.
pub fn map_kernel_identity_page(paddr: PhysAddr) -> MmResult<KernelIdentityPage> {
    let guard = kernel_aspace().lock_irqsave();
    let root = guard.page_table_root();
    // SAFETY: the guard serializes mutable table access with every kernel
    // mapping mutation; the allocator serves the shared paging pool.
    let mut table = unsafe { PageTableRef::from_paddr(root, PagingAllocator) };
    let vaddr = VirtAddr::from_usize(paddr.as_usize());
    if let Ok((mapped, ..)) = table.query(vaddr) {
        if mapped == paddr {
            // A stale mapping of the same page (e.g. a leaked predecessor)
            // becomes this owner's responsibility to remove on drop.
            drop(guard);
            return Ok(KernelIdentityPage { vaddr });
        }
        warn!("kexec trampoline identity VA {vaddr:?} already maps {mapped:?}, not {paddr:?}");
        return Err(MmError::BadState("kexec trampoline identity conflict"));
    }
    table
        .map(&MapConfig {
            vaddr,
            paddr,
            size: PAGE_SIZE_4K,
            pte: MappingFlags::READ | MappingFlags::WRITE | MappingFlags::EXECUTE,
            allow_huge: false,
            flush: true,
        })
        .map_err(|error| {
            warn!("kexec trampoline identity map at {paddr:?} failed: {error:?}");
            MmError::BadState("cannot map kexec trampoline page")
        })?;
    drop(guard);
    Ok(KernelIdentityPage { vaddr })
}

/// Owner of a RISC-V trampoline identity mapping in the kernel page table.
pub struct KernelIdentityPage {
    vaddr: VirtAddr,
}

impl Drop for KernelIdentityPage {
    fn drop(&mut self) {
        let guard = kernel_aspace().lock_irqsave();
        let root = guard.page_table_root();
        // SAFETY: the guard serializes mutable table access; the page-table
        // allocator owns any frames detached by the unmap.
        let mut table = unsafe { PageTableRef::from_paddr(root, PagingAllocator) };
        if let Err(error) = table.unmap(self.vaddr, PAGE_SIZE_4K) {
            warn!(
                "kexec trampoline identity unmap at {:?} failed: {:?}",
                self.vaddr, error
            );
        }
    }
}

/// Installs the global kernel page-table root before a terminal handoff.
pub fn install_kernel_page_table() {
    let root = kernel_page_table_root();
    // SAFETY: the caller runs at a terminal single-CPU handoff boundary; the
    // kernel address space remains live for the rest of this image.
    unsafe {
        ax_hal::KernelMmu::write_kernel_page_table(root);
    }
    // AArch64 executes the trampoline at its identity address through TTBR0.
    // The caller installs a dedicated low-half root via
    // `prepare_kexec_identity_page`; the kernel address space's low-half vmap
    // allocations must not be reused for that identity page.
    ax_hal::KernelMmu::flush_tlb(None);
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

#[cfg(target_arch = "aarch64")]
pub fn prepare_kexec_identity_page(paddr: PhysAddr) -> MmResult<KexecIdentityPage> {
    let page = paddr.align_down_4k();
    let vaddr = VirtAddr::from_usize(page.as_usize());
    let mut aspace = AddrSpace::new_empty(vaddr, PAGE_SIZE_4K)?;
    aspace.map_linear(
        vaddr,
        page,
        PAGE_SIZE_4K,
        MappingFlags::READ | MappingFlags::WRITE | MappingFlags::EXECUTE,
    )?;
    Ok(KexecIdentityPage { aspace })
}

/// Visits the root and non-leaf frames of the page table currently installed
/// in hardware.
///
/// A userspace process runs with a user root whose kernel half is shared; the
/// global kernel address space root is not necessarily active. The caller must
/// own the current CPU at a terminal handoff boundary where no concurrent
/// mutation can occur.
pub fn visit_current_table_frames<E>(
    visit: impl FnMut(PhysAddr, usize) -> Result<(), E>,
) -> Result<(), E> {
    // SAFETY: the caller guarantees exclusive access to the active hierarchy
    // and that it stays installed for the duration of the visit.
    let table = unsafe {
        PageTableRef::from_paddr(ax_hal::KernelMmu::read_kernel_page_table(), PagingAllocator)
    };
    table.visit_table_frames(visit)
}
