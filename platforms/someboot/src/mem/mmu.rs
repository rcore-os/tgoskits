use page_table_generic::PageTable;
pub use page_table_generic::{PagingError, PagingResult};

use crate::{boot_cell::BootCell, mem::ram::Ram};

pub type ArchPageTable<A> = PageTable<<crate::arch::Arch as crate::ArchTrait>::P, A>;

pub type ArchPte = <<crate::arch::Arch as crate::ArchTrait>::P as page_table_generic::TableMeta>::P;

/// Cacheability used while constructing boot-time leaf descriptors.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MemAttributes {
    /// Ordinary coherent memory.
    #[default]
    Normal,
    /// Ordinary coherent memory with a dedicated CPU-local alias.
    PerCpu,
    /// Device memory.
    Device,
    /// Uncached ordinary memory.
    Uncached,
}

/// Boot-time leaf descriptor attributes interpreted by each architecture.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PteConfig {
    pub read: bool,
    pub writable: bool,
    pub executable: bool,
    pub lower: bool,
    pub dirty: bool,
    pub global: bool,
    pub mem_attr: MemAttributes,
}

static BOOT_TABLE: BootCell<Option<ArchPageTable<Ram>>> = BootCell::new(None);

pub(crate) fn new_boot_table() -> ArchPageTable<Ram> {
    ArchPageTable::<Ram>::new(Ram).unwrap_or_else(|error| {
        crate::entry::abort_boot(format_args!(
            "failed to allocate the boot page table: {error}"
        ))
    })
}

pub fn new_page_table<A: page_table_generic::FrameAllocator>(
    allocator: A,
) -> Result<ArchPageTable<A>, PagingError> {
    ArchPageTable::<A>::new(allocator)
}

pub(crate) fn set_boot_table(table: ArchPageTable<Ram>) {
    // SAFETY: the primary installs the table before enabling paging or
    // publishing secondary boot metadata.
    unsafe {
        BOOT_TABLE.update(|current| {
            assert!(current.is_none(), "boot page table already installed");
            *current = Some(table);
        });
    }
}

pub(crate) fn boot_table_addr() -> usize {
    BOOT_TABLE
        .as_ref()
        .map_or(0, |table| table.root_paddr().as_usize())
}

/// Checks every page through the address the relocated console will use.
#[cfg(any(
    target_arch = "aarch64",
    target_arch = "riscv32",
    target_arch = "riscv64"
))]
pub(crate) fn verify_uart_mapping(
    table: &ArchPageTable<Ram>,
    region: &super::MemoryDescriptor,
    virt: usize,
) -> PagingResult {
    for offset in (0..region.size_in_bytes).step_by(super::page_size()) {
        let address = virt
            .checked_add(offset)
            .ok_or_else(|| PagingError::address_overflow("early UART virtual window"))?;
        let (phys, flags, _) = table.query(address.into())?;
        // RISC-V without the MAE extension relies on the device's PMA.
        let check_device = cfg!(any(target_arch = "aarch64", feature = "thead-mae"));
        if phys.as_usize() != region.physical_start + offset
            || !flags.read
            || !flags.writable
            || flags.executable
            || flags.lower
            || (check_device && flags.mem_attr != MemAttributes::Device)
        {
            return Err(PagingError::invalid_range("invalid boot UART page mapping"));
        }
    }
    Ok(())
}

pub fn is_mmu_enabled() -> bool {
    <crate::arch::Arch as crate::ArchTrait>::is_mmu_enabled()
}

pub(crate) fn is_kernel_relocated() -> bool {
    if crate::consts::VM_LOAD_ADDRESS == crate::consts::KERNEL_LOAD_ADDRESS {
        return true;
    }

    <crate::arch::Arch as crate::ArchTrait>::is_kernel_relocated_at(
        is_kernel_relocated as *const () as usize,
    )
}

pub trait PageTableOp {
    /// 映射虚拟地址范围到物理地址范围
    fn map(&mut self, config: &page_table_generic::MapConfig<PteConfig>) -> PagingResult;

    fn unmap(&mut self, start_vaddr: page_table_generic::VirtAddr, size: usize)
    -> PagingResult<()>;
}
