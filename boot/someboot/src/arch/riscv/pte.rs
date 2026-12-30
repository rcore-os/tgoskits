//! Boot mapping policy over CPU-owned RISC-V descriptors.

use ax_cpu::{
    PhysAddr, VirtAddr,
    paging::{DescriptorFlags, PageTableEntry, Pte, TableMeta},
};

use crate::mem::{MemoryCache, PteConfig};

#[derive(Clone, Copy, Debug, Default)]
#[repr(transparent)]
pub struct Entry(Pte);

impl PageTableEntry for Entry {
    type PteConfig = PteConfig;

    fn new_page(paddr: PhysAddr, config: Self::PteConfig, _is_huge: bool) -> Self {
        let mut flags = DescriptorFlags::V | DescriptorFlags::A;
        flags.set(DescriptorFlags::R, config.read);
        flags.set(DescriptorFlags::W, config.writable);
        flags.set(DescriptorFlags::X, config.executable);
        flags.set(DescriptorFlags::U, config.lower);
        flags.set(DescriptorFlags::G, config.global);
        flags.set(DescriptorFlags::D, config.writable || config.dirty);
        #[cfg(feature = "thead-mae")]
        {
            flags |= DescriptorFlags::SH;
            match config.cache {
                MemoryCache::Device => flags |= DescriptorFlags::SO,
                MemoryCache::Uncached => flags |= DescriptorFlags::B,
                MemoryCache::Normal => {
                    flags |= DescriptorFlags::B | DescriptorFlags::C;
                }
            }
        }
        Self(Pte::from_parts(paddr, flags))
    }

    fn new_table(paddr: PhysAddr) -> Self {
        Self(Pte::from_parts(paddr, DescriptorFlags::V))
    }

    fn paddr(&self, _is_dir: bool) -> PhysAddr {
        self.0.paddr(false)
    }

    fn validate_paddr(&self, is_dir: bool) -> page_table_generic::PagingResult {
        self.0.validate_paddr(is_dir)
    }

    fn config(&self, _is_dir: bool) -> Self::PteConfig {
        let flags = self.0.flags();
        PteConfig {
            read: flags.contains(DescriptorFlags::R),
            writable: flags.contains(DescriptorFlags::W),
            executable: flags.contains(DescriptorFlags::X),
            lower: flags.contains(DescriptorFlags::U),
            global: flags.contains(DescriptorFlags::G),
            dirty: flags.contains(DescriptorFlags::D),
            cache: memory_attribute(flags),
        }
    }

    fn present(&self) -> bool {
        self.0.present()
    }

    fn huge(&self, is_dir: bool) -> bool {
        // Boot mappings do not use the runtime's software non-present marker.
        is_dir
            && self
                .0
                .flags()
                .intersects(DescriptorFlags::R | DescriptorFlags::W | DescriptorFlags::X)
    }

    fn unused(&self) -> bool {
        self.0.unused()
    }

    fn clear(&mut self) {
        self.0.clear();
    }
}

#[cfg(feature = "thead-mae")]
fn memory_attribute(flags: DescriptorFlags) -> MemoryCache {
    let attributes = flags
        & (DescriptorFlags::SEC
            | DescriptorFlags::SH
            | DescriptorFlags::B
            | DescriptorFlags::C
            | DescriptorFlags::SO);
    if attributes.bits() == (DescriptorFlags::SO | DescriptorFlags::SH).bits() {
        MemoryCache::Device
    } else if attributes.bits() == (DescriptorFlags::B | DescriptorFlags::SH).bits() {
        MemoryCache::Uncached
    } else {
        MemoryCache::Normal
    }
}

#[cfg(not(feature = "thead-mae"))]
fn memory_attribute(_flags: DescriptorFlags) -> MemoryCache {
    MemoryCache::Normal
}

#[derive(Clone, Copy)]
pub struct Generic;

impl TableMeta for Generic {
    type P = Entry;

    const PAGE_SIZE: usize = 0x1000;
    #[cfg(target_arch = "riscv32")]
    const LEVEL_BITS: &'static [usize] = &[10, 10];
    #[cfg(target_arch = "riscv64")]
    const LEVEL_BITS: &'static [usize] = &[9, 9, 9];
    const MAX_BLOCK_LEVEL: usize = 1;

    fn flush(_vaddr: Option<VirtAddr>) {
        ax_cpu::mmu::flush_tlb(None);
    }
}
