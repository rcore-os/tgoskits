//! RISC-V Sv32 page-table entry format.

use ax_memory_addr::{PAGE_SIZE_4K, PhysAddr};
use page_table_generic::{PageTableEntry, PagingError, PagingResult};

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
    ///
    /// Sv32 descriptors are 32 bits; wider input is rejected instead of
    /// silently discarding its upper bits.
    pub const fn from_bits(bits: u64) -> Self {
        assert!(bits >> 32 == 0, "Sv32 descriptor exceeds 32 bits");
        Self(bits as u32)
    }

    /// Returns the hardware descriptor, zero-extended for generic callers.
    pub const fn bits(self) -> u64 {
        self.0 as u64
    }
    /// Physical address width encoded by PTE bits 31:10: PA[33:12].
    const PHYSICAL_ADDRESS_BITS: u32 = 34;
    /// Physical page base field mask: PTE bits 31:10.
    const PTE_PHYS_MASK: u32 = 0xffff_fc00;

    /// Returns the descriptor flags, excluding the physical page number.
    pub fn flags(self) -> DescriptorFlags {
        DescriptorFlags::from_bits_truncate(self.0)
    }

    /// Decodes one descriptor's PA[33:12] and rejects addresses that the
    /// target's `PhysAddr` cannot represent.
    fn try_decode_physical_page_base(pte: u32) -> Option<PhysAddr> {
        let paddr = ((pte & Self::PTE_PHYS_MASK) as u64) << 2;
        usize::try_from(paddr).ok().map(PhysAddr::from_usize)
    }

    /// Decodes the physical page base at the infallible descriptor boundary.
    ///
    /// A raw foreign descriptor can encode a valid 34-bit Sv32 PPN that does
    /// not fit in a 32-bit `PhysAddr`; fail explicitly instead of truncating.
    fn physical_page_base(self) -> PhysAddr {
        Self::try_decode_physical_page_base(self.0).unwrap_or_else(|| {
            panic!(
                "Sv32 physical page base {:#x} does not fit in PhysAddr",
                ((self.0 & Self::PTE_PHYS_MASK) as u64) << 2
            )
        })
    }

    /// Fallible page-base decode for validating foreign page-table entries.
    pub fn try_paddr(&self, _is_dir: bool) -> Option<PhysAddr> {
        Self::try_decode_physical_page_base(self.0)
    }

    /// Encodes a physical page base and flags without selecting mapping policy.
    /// Low address bits are discarded; callers installing the descriptor must
    /// enforce the selected paging mode's alignment and reserved-bit rules.
    pub const fn from_parts(paddr: PhysAddr, flags: DescriptorFlags) -> Self {
        let raw = paddr.as_usize() as u64;
        assert!(
            raw >> Self::PHYSICAL_ADDRESS_BITS == 0,
            "Sv32 physical address exceeds 34 bits"
        );
        Self((((raw >> 12) << 10) as u32) | flags.bits())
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

    fn validate_paddr(&self, is_dir: bool) -> PagingResult {
        self.try_paddr(is_dir).map(|_| ()).ok_or_else(|| {
            PagingError::address_overflow("Sv32 physical page base exceeds PhysAddr")
        })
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

    fn raw_descriptor(paddr: u64, flags: DescriptorFlags) -> u32 {
        assert!(paddr >> Rv32Pte::PHYSICAL_ADDRESS_BITS == 0);
        ((((paddr >> 12) << 10) as u32) | flags.bits())
    }

    #[test]
    fn sv32_physical_page_base_accepts_max_representable_page() {
        let paddr = PhysAddr::from_usize(0xffff_f000);
        let leaf = Rv32Pte::from_parts(
            paddr,
            DescriptorFlags::V | DescriptorFlags::R | DescriptorFlags::W,
        );
        assert_eq!(leaf.paddr(false), paddr);
        assert_eq!(leaf.paddr(true), paddr);
        assert!(leaf.validate_paddr(false).is_ok());
        let table = Rv32Pte::from_parts(paddr, DescriptorFlags::V);
        assert_eq!(table.paddr(true), paddr);
        assert!(table.validate_paddr(true).is_ok());
    }

    #[test]
    fn sv32_raw_descriptors_reject_unrepresentable_ppn_for_leaf_and_directory() {
        for paddr in [0x1_0000_0000u64, 0x3_ffff_f000u64] {
            let leaf = Rv32Pte::from_bits(raw_descriptor(
                paddr,
                DescriptorFlags::V | DescriptorFlags::R | DescriptorFlags::W | DescriptorFlags::X,
            ) as u64);
            let directory = Rv32Pte::from_bits(raw_descriptor(paddr, DescriptorFlags::V) as u64);
            for pte in [leaf, directory] {
                for is_dir in [false, true] {
                    assert!(pte.try_paddr(is_dir).is_none());
                    assert_eq!(
                        pte.validate_paddr(is_dir),
                        Err(PagingError::address_overflow(
                            "Sv32 physical page base exceeds PhysAddr"
                        ))
                    );
                }
            }
        }
    }

    #[test]
    #[should_panic(expected = "does not fit in PhysAddr")]
    fn sv32_paddr_rejects_unrepresentable_ppn_explicitly() {
        let pte = Rv32Pte::from_bits(raw_descriptor(0x1_0000_0000, DescriptorFlags::V) as u64);
        let _ = pte.paddr(false);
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
