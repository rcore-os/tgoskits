//! Local address translation hardware operations.

#[cfg(feature = "uspace")]
pub use crate::arch::current::asm::install_user_address_space;
#[cfg(not(target_arch = "riscv32"))]
pub use crate::arch::current::asm::{
    address_space_tag_capacity, flush_tlb, read_kernel_page_table, read_user_page_table,
    write_kernel_page_table, write_user_page_table,
};

/// Hardware translation state installed while the caller owns its page tables.
/// Software identities, tag generations and mapping epochs belong to the runtime.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HardwareAddressSpace {
    root: ax_memory_addr::PhysAddr,
    tag: u16,
}

impl HardwareAddressSpace {
    /// Carries a page-table root and hardware tag; tag zero requests a full flush.
    /// Creating this value does not access or activate the page tables.
    pub const fn new(root: ax_memory_addr::PhysAddr, tag: u16) -> Self {
        Self { root, tag }
    }

    /// Returns the physical root address.
    pub const fn root(self) -> ax_memory_addr::PhysAddr {
        self.root
    }

    /// Returns the hardware tag, with zero reserved for the full-flush path.
    pub const fn hardware_tag(self) -> u16 {
        self.tag
    }
}

#[cfg(not(target_arch = "riscv32"))]
#[path = "mmu_native.rs"]
mod native;
#[cfg(not(target_arch = "riscv32"))]
pub use native::*;
