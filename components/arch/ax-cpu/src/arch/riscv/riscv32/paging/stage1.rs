//! RISC-V Sv32 page-table entry format.

use ax_memory_addr::{PAGE_SIZE_4K, PhysAddr};
use page_table_generic::PageTableEntry;

use crate::paging::MappingFlags;

pub(crate) const PAGE_SIZE: usize = PAGE_SIZE_4K;
pub(crate) const LEVEL_BITS: &[usize] = &[10, 10];
pub(crate) const MAX_BLOCK_LEVEL: usize = 2;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug)]
    /// Hardware descriptor flags for Sv32.
    pub struct DescriptorFlags: u32 {
        /// Valid translation.
        const V = 1 << 0;
        /// Readable leaf.
        const R = 1 << 1;
        /// Writable leaf.
        const W = 1 << 2;
        /// Executable leaf.
        const X = 1 << 3;
        /// User-accessible leaf.
        const U = 1 << 4;
        /// Global translation.
        const G = 1 << 5;
        /// Accessed.
        const A = 1 << 6;
        /// Dirty.
        const D = 1 << 7;
        // RSW bit 0 records the structural leaf shape while V is clear.
        /// Software marker retaining the shape of an invalid block.
        const NON_PRESENT_HUGE = 1 << 8;
    }
}

/// RISC-V Sv32 page-table entry.
#[derive(Clone, Copy, Default)]
#[repr(transparent)]
pub struct Rv32Pte(u32);

/// Native stage-one page-table descriptor.
pub type Pte = Rv32Pte;

impl Rv32Pte {
    /// Wraps a hardware descriptor without installing it.
    pub const fn from_bits(bits: u64) -> Self {
        Self(bits as u32)
    }

    /// Returns the hardware descriptor, zero-extended for generic callers.
    pub const fn bits(self) -> u64 {
        self.0 as u64
    }
    /// Physical page number field width: PTE bits 31:10.
    const PPN_MASK: u64 = (1 << 22) - 1;
    /// Physical page base field mask: PTE bits 31:10.
    const PTE_PHYS_MASK: u32 = 0xffff_fc00;

    /// Returns the descriptor flags, excluding the physical page number.
    pub fn flags(self) -> DescriptorFlags {
        DescriptorFlags::from_bits_truncate(self.0)
    }

    const fn encode_physical_page_base(paddr: u64) -> u32 {
        (((paddr >> 12) & Self::PPN_MASK) << 10) as u32
    }

    const fn decode_physical_page_base(pte: u32) -> u64 {
        ((pte & Self::PTE_PHYS_MASK) as u64) << 2
    }

    fn physical_page_base(self) -> PhysAddr {
        // PTE[31:10] is PA[33:12]; Sv32 uses up to 34-bit physical addresses.
        PhysAddr::from_usize(Self::decode_physical_page_base(self.0) as usize)
    }

    /// Encodes a physical page base and flags without selecting mapping policy.
    /// Low address bits are discarded; callers installing the descriptor must
    /// enforce the selected paging mode's alignment and reserved-bit rules.
    pub const fn from_parts(paddr: PhysAddr, flags: DescriptorFlags) -> Self {
        Self(Self::encode_physical_page_base(paddr.as_usize() as u64) | flags.bits())
    }

    fn leaf_flags(config: MappingFlags) -> DescriptorFlags {
        let mut flags = DescriptorFlags::A | DescriptorFlags::D;
        if !config.is_empty() {
            flags |= DescriptorFlags::V;
        }
        if config.intersects(MappingFlags::READ | MappingFlags::WRITE) {
            flags |= DescriptorFlags::R;
        }
        if config.contains(MappingFlags::WRITE) {
            flags |= DescriptorFlags::W;
        }
        if config.contains(MappingFlags::EXECUTE) {
            flags |= DescriptorFlags::X;
        }
        if config.contains(MappingFlags::USER) {
            flags |= DescriptorFlags::U;
        }
        flags
    }
}

impl PageTableEntry for Rv32Pte {
    type PteConfig = MappingFlags;

    fn new_page(paddr: PhysAddr, config: Self::PteConfig, is_huge: bool) -> Self {
        if config.is_empty() && paddr.as_usize() == 0 {
            return Self(0);
        }
        let mut flags = Self::leaf_flags(config);
        if config.is_empty() && is_huge {
            flags |= DescriptorFlags::NON_PRESENT_HUGE;
        }
        Self::from_parts(paddr, flags)
    }

    fn new_table(paddr: PhysAddr) -> Self {
        Self::from_parts(paddr, DescriptorFlags::V)
    }

    fn paddr(&self, _is_dir: bool) -> PhysAddr {
        self.physical_page_base()
    }

    fn config(&self, _is_dir: bool) -> Self::PteConfig {
        let flags = self.flags();
        if !flags.contains(DescriptorFlags::V) {
            return MappingFlags::empty();
        }
        let mut config = MappingFlags::empty();
        config.set(MappingFlags::READ, flags.contains(DescriptorFlags::R));
        config.set(MappingFlags::WRITE, flags.contains(DescriptorFlags::W));
        config.set(MappingFlags::EXECUTE, flags.contains(DescriptorFlags::X));
        config.set(MappingFlags::USER, flags.contains(DescriptorFlags::U));
        config
    }

    fn present(&self) -> bool {
        self.flags().contains(DescriptorFlags::V)
    }

    fn huge(&self, is_dir: bool) -> bool {
        is_dir
            && self.flags().intersects(
                DescriptorFlags::R | DescriptorFlags::X | DescriptorFlags::NON_PRESENT_HUGE,
            )
    }

    fn unused(&self) -> bool {
        self.0 == 0
    }

    fn clear(&mut self) {
        self.0 = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sv32_physical_page_base_roundtrips_full_ppn() {
        for paddr in [0u64, 0x4000, 0x1_0000_0000, 0x3_ffff_f000] {
            let pte = Rv32Pte::encode_physical_page_base(paddr);
            assert_eq!(Rv32Pte::decode_physical_page_base(pte), paddr);
        }
        let pte = Rv32Pte::from_parts(PhysAddr::from_usize(0x1234_5000), DescriptorFlags::V);
        assert_eq!(pte.paddr(false).as_usize(), 0x1234_5000);
    }
}
impl core::fmt::Debug for Rv32Pte {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Rv32Pte")
            .field("raw", &self.0)
            .field("config", &self.config(false))
            .finish()
    }
}
