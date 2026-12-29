//! ARMv7-A short-descriptor stage-one provider for QEMU virt.

use core::arch::asm;

use arceos::platform::{
    arch::paging::{MappingFlags, PagingResult, StageOneGeometry},
    mem::{PhysAddr, VirtAddr},
};

use super::board::{GIC_START, RAM_END, RAM_START, TEXT_END, TEXT_START, UART_START};

const SECTION_BYTES: usize = 1 << 20;
const TYPE_MASK: usize = 3;
const SECTION: usize = 2;
const COARSE_TABLE: usize = 1;
const SMALL_PAGE: usize = 2;
const INACTIVE_SECTION: usize = 1 << 4;

#[repr(align(16384))]
struct FirstLevel([u32; 4096]);

static mut BOOT_TABLE: FirstLevel = FirstLevel([0; 4096]);
struct ShortDescriptors;

pub(super) unsafe fn activate_boot_tables() {
    // SAFETY: the bootstrap CPU owns the final, aligned static table. This
    // storage is retained when the runtime builds and switches to its root.
    let entries = unsafe { (&raw mut BOOT_TABLE.0).cast::<u32>() };
    let rw = MappingFlags::READ | MappingFlags::WRITE;
    let rx = MappingFlags::READ | MappingFlags::EXECUTE;
    for address in (RAM_START..RAM_END).step_by(SECTION_BYTES) {
        let flags = if (TEXT_START..TEXT_END).contains(&address) {
            rx
        } else {
            rw
        };
        unsafe {
            entries
                .add(address / SECTION_BYTES)
                .write(encode_leaf(address, flags, true) as u32)
        };
    }
    for address in [GIC_START, UART_START] {
        let entry = encode_leaf(address, rw | MappingFlags::DEVICE, true);
        unsafe { entries.add(address / SECTION_BYTES).write(entry as u32) };
    }
    let mut control: u32;
    // SAFETY: select short descriptors with all virtual addresses through
    // TTBR0, domain zero as Client, and no existing translation tag.
    unsafe {
        asm!(
            "dsb sy",
            "mcr p15, 0, {zero}, c2, c0, 2",
            "mcr p15, 0, {client}, c3, c0, 0",
            "mcr p15, 0, {zero}, c13, c0, 1",
            "mcr p15, 0, {root}, c2, c0, 0",
            "isb",
            "mrc p15, 0, {control}, c1, c0, 0",
            zero = in(reg) 0usize,
            client = in(reg) 1usize,
            root = in(reg) entries,
            control = out(reg) control,
            options(nostack),
        );
    }
    flush_tlb();
    // Use extended permissions with native TEX interpretation, including XN.
    control = (control | (1 << 23) | 1) & !((1 << 28) | (1 << 29));
    // SAFETY: the prepared table preserves the executing code, stack, and devices.
    unsafe {
        asm!("mcr p15, 0, {0}, c1, c0, 0", "isb", in(reg) control, options(nostack));
    }
}

// SAFETY: ARMv7 short descriptors use native u32 words and reserve all-zero
// descriptor words as invalid. The runtime walks the live TTBR0 hierarchy.
arceos::platform::arch::paging::stage_one_descriptors::impl_trait! {
    unsafe impl StageOneDescriptors for ShortDescriptors {
        fn geometry() -> StageOneGeometry {
            StageOneGeometry { level_bits: &[12, 8], max_block_level: 2, strict_address_width: true }
        }

        fn canonicalize_vaddr(addr: VirtAddr) -> VirtAddr {
            addr
        }

        fn new_page(addr: PhysAddr, flags: MappingFlags, huge: bool) -> usize {
            encode_leaf(addr.as_usize(), flags, huge)
        }

        fn new_table(addr: PhysAddr) -> usize {
            (addr.as_usize() & 0xffff_fc00) | COARSE_TABLE
        }

        fn paddr(raw: usize, is_dir: bool) -> PhysAddr {
            let mask = if is_section(raw, is_dir) {
                0xfff0_0000
            } else if is_dir {
                0xffff_fc00
            } else {
                0xffff_f000
            };
            PhysAddr::from_usize(raw & mask)
        }

        fn config(raw: usize, is_dir: bool) -> MappingFlags {
            if raw & TYPE_MASK == 0 || (is_dir && !is_section(raw, true)) {
                MappingFlags::empty()
            } else {
                decode_leaf(raw, is_dir)
            }
        }

        fn present(raw: usize) -> bool {
            raw & TYPE_MASK != 0
        }

        fn huge(raw: usize, is_dir: bool) -> bool {
            is_section(raw, is_dir)
        }

        fn unused(raw: usize) -> bool {
            raw == 0
        }

        fn requires_break_before_make(previous: usize, next: usize, _is_dir: bool) -> bool {
            previous != next
        }
    }
}

arceos::platform::arch::paging::stage_one_invalidation::impl_trait! {
    impl StageOneInvalidation for ShortDescriptors {
        fn flush(_addr: Option<VirtAddr>) {
            flush_tlb();
        }

        fn flush_batch(addrs: &[VirtAddr]) {
            if !addrs.is_empty() {
                flush_tlb();
            }
        }

        fn flush_leaf_batch(addrs: &[VirtAddr]) {
            Self::flush_batch(addrs);
        }

        fn prepare_break_before_make() -> PagingResult {
            // The static board admits exactly one CPU. Local invalidation is
            // therefore the complete domain for every stage-one table.
            Ok(())
        }

        fn flush_before_make(_addr: VirtAddr, _page_size: usize) -> PagingResult {
            flush_tlb();
            Ok(())
        }

        fn flush_after_make(_addr: VirtAddr, _page_size: usize) -> PagingResult {
            flush_tlb();
            Ok(())
        }

        fn complete_replaced_leaf(_addr: VirtAddr) {
            flush_tlb();
        }

        fn publish_new_mapping(_addr: VirtAddr, _config: arceos::platform::arch::paging::MappingFlags) {
            flush_tlb();
        }
    }
}

arceos::platform::arch::paging::kernel_mmu::impl_trait! {
    impl KernelMmu for ShortDescriptors {
        fn read_kernel_page_table() -> PhysAddr {
            let root: usize;
            // SAFETY: this only reads the configured SVC translation root.
            unsafe { asm!("mrc p15, 0, {0}, c2, c0, 0", out(reg) root, options(nostack)) };
            PhysAddr::from_usize(root & 0xffff_c000)
        }

        unsafe fn write_kernel_page_table(root: PhysAddr) {
            assert_eq!(root.as_usize() & 0x3fff, 0, "TTBR0 must be aligned to 16 KiB");
            // SAFETY: the caller retains execution and table storage through the switch.
            unsafe {
                asm!("dsb sy", "mcr p15, 0, {0}, c2, c0, 0", "isb",
                    in(reg) root.as_usize(), options(nostack));
            }
        }

        fn flush_tlb(_addr: Option<VirtAddr>) {
            flush_tlb();
        }

        fn flush_tlb_range(_start: VirtAddr, size: usize) {
            if size != 0 {
                flush_tlb();
            }
        }

        fn address_space_tag_capacity() -> u32 {
            // The board reserves a single fixed translation tag, ASID zero.
            1
        }

        fn update_mmu_cache(_addr: VirtAddr) {
            flush_tlb();
        }

        fn flush_icache_all() {
            // SAFETY: ICIALLU invalidates local instruction cache state only.
            unsafe {
                asm!("dsb sy", "mcr p15, 0, {0}, c7, c5, 0", "dsb sy", "isb",
                    in(reg) 0usize, options(nostack));
            }
        }
    }
}

fn encode_leaf(address: usize, flags: MappingFlags, section: bool) -> usize {
    let address = address & if section { 0xfff0_0000 } else { 0xffff_f000 };
    if flags.is_empty() {
        // The low bits of a fault descriptor are ignored by the hardware.
        return address
            | if section && address != 0 {
                INACTIVE_SECTION
            } else {
                0
            };
    }
    let (xn, ap, tex, apx, shared) = leaf_fields(section);
    let memory_type = if flags.contains(MappingFlags::DEVICE) {
        1 << 2
    } else if flags.contains(MappingFlags::UNCACHED) {
        1 << tex
    } else {
        (1 << tex) | (1 << 3) | (1 << 2)
    };
    let access = if flags.contains(MappingFlags::USER) {
        3
    } else {
        1
    } << ap;
    let writable = if flags.contains(MappingFlags::WRITE) {
        0
    } else {
        1 << apx
    };
    let execute = if flags.contains(MappingFlags::EXECUTE) {
        0
    } else {
        1 << xn
    };
    let kind = if section { SECTION } else { SMALL_PAGE };
    address | kind | memory_type | access | writable | execute | (1 << shared)
}

fn decode_leaf(raw: usize, section: bool) -> MappingFlags {
    let (xn, ap, tex, apx, _shared) = leaf_fields(section);
    let mut flags = MappingFlags::READ;
    flags.set(MappingFlags::WRITE, raw & (1 << apx) == 0);
    flags.set(MappingFlags::USER, (raw >> ap) & 3 == 3);
    flags.set(MappingFlags::EXECUTE, raw & (1 << xn) == 0);
    flags.set(MappingFlags::DEVICE, raw & (7 << tex) == 0);
    flags.set(
        MappingFlags::UNCACHED,
        raw & ((7 << tex) | (3 << 2)) == 1 << tex,
    );
    flags
}

const fn leaf_fields(section: bool) -> (usize, usize, usize, usize, usize) {
    if section {
        (4, 10, 12, 15, 16)
    } else {
        (0, 4, 6, 9, 10)
    }
}

fn is_section(raw: usize, is_dir: bool) -> bool {
    is_dir
        && match raw & TYPE_MASK {
            SECTION => true,
            0 => raw & INACTIVE_SECTION != 0,
            _ => false,
        }
}

fn flush_tlb() {
    // SAFETY: TLBIALL affects only the boot CPU. The two barriers order page
    // table stores before invalidation and subsequent accesses after it.
    unsafe {
        asm!("dsb sy", "mcr p15, 0, {0}, c8, c7, 0", "dsb sy", "isb",
            in(reg) 0usize, options(nostack));
    }
}
