//! Sv32 descriptor encoding, available as data without enabling an MMU.

use ax_memory_addr::{PAGE_SIZE_4K, PhysAddr};
use page_table_generic::PageTableEntry;

use crate::paging::MappingFlags;

pub(crate) const PAGE_SIZE: usize = PAGE_SIZE_4K;
pub(crate) const LEVEL_BITS: &[usize] = &[10, 10];
pub(crate) const MAX_BLOCK_LEVEL: usize = 2;

bitflags::bitflags! {
    /// Architectural Sv32 PTE flags and one software invalid-huge marker.
    #[derive(Clone, Copy, Debug)]
    pub struct DescriptorFlags: u32 {
        /// Valid PTE.
        const V = 1 << 0;
        /// Readable leaf.
        const R = 1 << 1;
        /// Writable leaf.
        const W = 1 << 2;
        /// Executable leaf.
        const X = 1 << 3;
        /// User-accessible leaf.
        const U = 1 << 4;
        /// Global mapping.
        const G = 1 << 5;
        /// Accessed leaf.
        const A = 1 << 6;
        /// Dirty leaf.
        const D = 1 << 7;
        /// Software shape marker for an invalid huge leaf.
        const NON_PRESENT_HUGE = 1 << 8;
    }
}

/// A 32-bit Sv32 page-table entry.
#[repr(transparent)]
#[derive(Clone, Copy, Default)]
pub struct Pte(u32);

impl Pte {
    const PPN_MASK: u32 = 0x003f_ffff;

    /// Returns descriptor flag bits.
    pub fn flags(self) -> DescriptorFlags {
        DescriptorFlags::from_bits_truncate(self.0)
    }

    /// Encodes a page-aligned address and flags.
    pub const fn from_parts(paddr: PhysAddr, flags: DescriptorFlags) -> Self {
        Self((((paddr.as_usize() >> 12) as u32 & Self::PPN_MASK) << 10) | flags.bits())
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

impl PageTableEntry for Pte {
    type PteConfig = MappingFlags;

    fn new_page(paddr: PhysAddr, config: MappingFlags, is_huge: bool) -> Self {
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
        PhysAddr::from_usize((((self.0 >> 10) & Self::PPN_MASK) as usize) << 12)
    }

    fn config(&self, _is_dir: bool) -> MappingFlags {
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

impl core::fmt::Debug for Pte {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Sv32Pte")
            .field("raw", &self.0)
            .field("config", &self.config(false))
            .finish()
    }
}
