//! Binding of the official processor's stage-one table format.

use ax_cpu::{PhysAddr, VirtAddr};
use ax_plat::arch::paging::{MappingFlags, StageOneGeometry};
use page_table_generic::{PageTableEntry, PagingResult, TableMeta};

#[cfg(all(target_arch = "aarch64", feature = "hv"))]
type NativeMeta = ax_cpu::paging::El2PagingMeta;
#[cfg(not(all(target_arch = "aarch64", feature = "hv")))]
type NativeMeta = ax_cpu::paging::ArchPagingMeta;

type NativePte = <NativeMeta as TableMeta>::P;

const _: () = {
    assert!(NativeMeta::PAGE_SIZE == 4096);
    assert!(core::mem::size_of::<NativePte>() == core::mem::size_of::<usize>());
    assert!(core::mem::align_of::<NativePte>() == core::mem::align_of::<usize>());
};

struct OfficialStageOne;

ax_plat::arch::bind_native_backend! {
    mod hardware;
}

// SAFETY: the native MMU uses this format and granule. Hosted tests may
// manipulate the same descriptors in memory without installing a root.
ax_plat::arch::paging::stage_one_descriptors::impl_trait! {
    unsafe impl StageOneDescriptors for OfficialStageOne {
        fn geometry() -> StageOneGeometry {
            StageOneGeometry {
                level_bits: NativeMeta::LEVEL_BITS,
                max_block_level: NativeMeta::MAX_BLOCK_LEVEL,
                strict_address_width: NativeMeta::STRICT_ADDRESS_WIDTH,
            }
        }

        fn canonicalize_vaddr(addr: VirtAddr) -> VirtAddr {
            NativeMeta::canonicalize_vaddr(addr)
        }

        fn new_page(addr: PhysAddr, flags: MappingFlags, huge: bool) -> usize {
            NativePte::new_page(addr, flags, huge).bits() as usize
        }

        fn new_table(addr: PhysAddr) -> usize {
            NativePte::new_table(addr).bits() as usize
        }

        fn paddr(raw: usize, is_dir: bool) -> PhysAddr {
            PageTableEntry::paddr(&NativePte::from_bits(raw as u64), is_dir)
        }

        fn validate_paddr(raw: usize, is_dir: bool) -> PagingResult {
            PageTableEntry::validate_paddr(&NativePte::from_bits(raw as u64), is_dir)
        }

        fn config(raw: usize, is_dir: bool) -> MappingFlags {
            NativePte::from_bits(raw as u64).config(is_dir)
        }

        fn present(raw: usize) -> bool {
            NativePte::from_bits(raw as u64).present()
        }

        fn huge(raw: usize, is_dir: bool) -> bool {
            NativePte::from_bits(raw as u64).huge(is_dir)
        }

        fn unused(raw: usize) -> bool {
            NativePte::from_bits(raw as u64).unused()
        }

        fn requires_break_before_make(previous: usize, next: usize, is_dir: bool) -> bool {
            NativePte::from_bits(previous as u64)
                .requires_break_before_make(&NativePte::from_bits(next as u64), is_dir)
        }
    }
}
