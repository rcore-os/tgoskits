//! Permanent roots retained for the AArch64 address-space transitions.
//!
//! `super::setup_page_table` builds one wide boot root. It covers every boot
//! RAM range, the kernel image in both address forms, the optional debug UART
//! and the CPU-local areas, and nothing rewrites those mappings afterwards, so
//! the frames stay reserved for the whole boot. That root is a boot-time
//! statement about what the boot CPU had to touch; it is not a licence for a
//! later CPU to inherit the same view.
//!
//! This module keeps two further roots, both allocated from the boot RAM
//! allocator while the boot CPU is the only CPU and before
//! `crate::mem::memory_map_setup` books the boot data:
//!
//! * an empty EL1 lower-half root. Every EL1 CPU installs it in `TTBR0_EL1`
//!   once it runs at its final virtual address, so a stale low address can no
//!   longer be resolved through firmware memory at physical address zero;
//! * a minimal secondary transition root. A secondary CPU loads it from its
//!   immutable boot record, enables translation and reaches its final entry
//!   with it.
//!
//! The minimal root maps only permanently reserved pages: the exact kernel
//! image range and the exact CPU-area range, each in identity form for the
//! low program counter, low boot stack and low metadata reads, and in its own
//! high alias for the terminal jump to the final entry and stack. It
//! deliberately omits allocatable RAM, firmware tables, the reclaimable
//! initramfs and every device, so a path that needs one of them below this
//! root must stop instead of widening it.
//!
//! Nothing here logs, touches a device, takes a lock or allocates: the code
//! that runs under the minimal root may only use the pages above.

use core::{arch::asm, cell::UnsafeCell, ops::Range};

use page_table_generic::{MapConfig, PagingError, PagingResult, VirtAddr};

#[cfg(not(feature = "hv"))]
use crate::arch::elx::set_user_table;
use crate::{
    arch::elx::{flush_tlb, set_kernal_table},
    boot_cell::BootCell,
    mem::{
        __kimage_va, MemAttributes, PageTableInfo, PteConfig, cpu_area_phys_to_virt, kimage_range,
        mmu::{ArchPageTable, new_boot_table},
        phys_to_virt,
        ram::Ram,
    },
    smp::{PerCpuMeta, cpu_area_region},
};

/// Ordinary coherent boot memory, matching the boot root's RAM leaves.
const NORMAL: PteConfig = PteConfig {
    read: true,
    writable: true,
    executable: true,
    lower: false,
    dirty: false,
    global: false,
    mem_attr: MemAttributes::Normal,
};

/// CPU-local alias, matching the boot root's per-CPU high mapping.
const PER_CPU: PteConfig = PteConfig {
    read: true,
    writable: true,
    executable: true,
    lower: false,
    dirty: false,
    global: false,
    mem_attr: MemAttributes::PerCpu,
};

/// Owns the dedicated empty lower-half root installed on every EL1 CPU.
///
/// The object keeps the root frame allocated for the whole boot: writing a
/// physical address of zero would let the walker read firmware memory, and
/// disabling walks in `TCR_EL1` would have to be undone for the next user
/// address space.
#[cfg(not(feature = "hv"))]
static EMPTY_LOWER_ROOT: BootCell<Option<ArchPageTable<Ram>>> = BootCell::new(None);

/// Owns the minimal root a secondary CPU starts on.
static TRANSITION_ROOT: BootCell<Option<ArchPageTable<Ram>>> = BootCell::new(None);

/// One machine word published by the boot CPU and read by later observers.
///
/// The boot CPU writes the word exactly once, so the asm blocks only have to
/// add release/acquire ordering on top of the compiler barrier every `asm!`
/// establishes.
struct BootFlag(UnsafeCell<usize>);

// SAFETY: the boot CPU is the only writer and writes once. The release and
// acquire sequences below order every store published before the flag.
unsafe impl Sync for BootFlag {}

impl BootFlag {
    const fn new() -> Self {
        Self(UnsafeCell::new(0))
    }

    /// Publishes the flag. Only the boot CPU calls this, once.
    fn publish(&self) {
        let slot = self.0.get();
        // SAFETY: `slot` is an aligned machine word owned by the boot CPU. The
        // leading barrier completes the earlier stores and the trailing one
        // makes this store itself visible to every observer.
        unsafe {
            asm!(
                "dsb ish",
                "str {value}, [{slot}]",
                "dsb ish",
                value = in(reg) 1usize,
                slot = in(reg) slot,
                options(nostack, preserves_flags),
            );
        }
    }

    /// Observes the flag after every store published before it.
    fn observe(&self) -> bool {
        let slot = self.0.get();
        let value: usize;
        // SAFETY: `slot` is an aligned machine word written at most once. The
        // trailing barrier keeps later accesses after this load.
        unsafe {
            asm!(
                "ldr {value}, [{slot}]",
                "dsb ish",
                value = out(reg) value,
                slot = in(reg) slot,
                options(nostack, preserves_flags),
            );
        }
        value != 0
    }
}

/// Whether the boot CPU retired the initial wide boot root for CPU startup.
static INITIAL_WB_ROOT_RETIRED: BootFlag = BootFlag::new();

/// Allocates the retained transition roots.
///
/// Called once on the boot CPU from `super::setup_page_table`, while the
/// boot RAM allocator is still the only allocator.
pub(super) fn reserve_transition_roots() -> PagingResult {
    #[cfg(not(feature = "hv"))]
    publish_root(&EMPTY_LOWER_ROOT, new_boot_table());

    let mut transition = new_boot_table();
    map_transition_windows(&mut transition)?;
    publish_root(&TRANSITION_ROOT, transition);
    Ok(())
}

/// Physical address of the empty EL1 lower-half root.
#[cfg(not(feature = "hv"))]
pub(crate) fn empty_lower_root_paddr() -> usize {
    root_paddr(&EMPTY_LOWER_ROOT)
}

/// Returns the root a secondary boot record must load, with its final root.
///
/// The minimal root replaces the boot root only when the primary installed a
/// distinct final root, which is the only case where the boot root is no
/// longer the address space later CPUs run in.
pub(crate) fn secondary_boot_root(boot_table: usize, final_table: usize) -> usize {
    transition_root_for(boot_table, final_table).unwrap_or(boot_table)
}

/// Publishes the retired state after every kickable record names its root.
pub(crate) fn publish_secondary_boot_root(boot_table: usize, final_table: usize) {
    if transition_root_for(boot_table, final_table).is_some() {
        INITIAL_WB_ROOT_RETIRED.publish();
    }
}

/// Reports whether the initial wide boot root was retired for CPU startup.
pub(crate) fn initial_wb_root_retired() -> bool {
    INITIAL_WB_ROOT_RETIRED.observe()
}

/// Installs the final address-space roots on a secondary CPU.
///
/// The CPU already runs at its final stack and entry under the minimal
/// transition root, so every address used here is a high alias that both that
/// root and the final root map.
///
/// # Safety
/// Execute once on the target secondary with local IRQs masked, after the
/// trampoline installed the minimal transition root and switched to the mapped
/// final stack and entry. The boot record must be published and immutable.
pub(crate) unsafe fn enter_final_root(cpu_meta_paddr: usize) {
    let meta = phys_to_virt(cpu_meta_paddr);
    // SAFETY: the primary published this immutable record before the firmware
    // started this CPU; the minimal root maps the CPU-local alias.
    let final_root = unsafe { (*meta.cast::<PerCpuMeta>()).primary_table_paddr };

    // The lower half of the minimal root only carried the bootstrap window.
    // EL2 has no EL1 lower-half root to switch.
    #[cfg(not(feature = "hv"))]
    {
        set_user_table(PageTableInfo {
            asid: 0,
            addr: empty_lower_root_paddr(),
        });
        ax_cpu::barrier::data_sync_system();
        ax_cpu::barrier::instruction_sync();
        flush_tlb(None);
    }

    set_kernal_table(PageTableInfo {
        asid: 0,
        addr: final_root,
    });
    ax_cpu::barrier::data_sync_system();
    ax_cpu::barrier::instruction_sync();
    flush_tlb(None);
}

/// Selects the minimal root when it replaces the boot root.
fn transition_root_for(boot_table: usize, final_table: usize) -> Option<usize> {
    let minimal = root_paddr(&TRANSITION_ROOT);
    (minimal != 0 && final_table != 0 && final_table != boot_table && final_table != minimal)
        .then_some(minimal)
}

fn publish_root(slot: &BootCell<Option<ArchPageTable<Ram>>>, table: ArchPageTable<Ram>) {
    // SAFETY: the boot CPU installs each retained root once, while it is the
    // only CPU and before any reader can observe the slot.
    unsafe {
        slot.update(|current| {
            assert!(current.is_none(), "boot page-table root already installed");
            *current = Some(table);
        });
    }
}

/// Publishes only the root physical address; the table stays owned here.
fn root_paddr(slot: &BootCell<Option<ArchPageTable<Ram>>>) -> usize {
    slot.as_ref()
        .map_or(0, |table| table.root_paddr().as_usize())
}

/// Maps the permanently reserved windows a secondary CPU needs.
fn map_transition_windows(table: &mut ArchPageTable<Ram>) -> PagingResult {
    let image = kimage_range();
    let cpu_area = cpu_area_region();
    let image_alias = alias_range(
        "secondary kernel image alias",
        __kimage_va(image.start) as usize,
        image.len(),
    )?;
    let cpu_alias = alias_range(
        "secondary CPU-area alias",
        cpu_area_phys_to_virt(cpu_area.start) as usize,
        cpu_area.len(),
    )?;
    validate_windows(&image, &cpu_area, &image_alias, &cpu_alias)?;

    // Identity leaves keep the low program counter, the low boot stack and the
    // low metadata reads valid until the terminal jump to the high entry.
    map_permanent(table, image.clone(), image.start, NORMAL)?;
    map_permanent(table, cpu_area.clone(), cpu_area.start, NORMAL)?;
    // High leaves carry the terminal jump: the kernel image in its final form
    // and the CPU-local alias the trampoline loads as its final stack.
    map_permanent(table, image_alias, image.start, NORMAL)?;
    map_permanent(table, cpu_alias, cpu_area.start, PER_CPU)
}

fn alias_range(what: &'static str, start: usize, size: usize) -> PagingResult<Range<usize>> {
    let end = start
        .checked_add(size)
        .ok_or_else(|| PagingError::address_overflow(what))?;
    Ok(start..end)
}

fn map_permanent(
    table: &mut ArchPageTable<Ram>,
    vaddr: Range<usize>,
    paddr: usize,
    pte: PteConfig,
) -> PagingResult {
    // Every window belongs to a range nothing rewrites after the handoff, so a
    // block descriptor never has to be split before it is retired.
    table.map(&MapConfig {
        vaddr: VirtAddr::from_usize(vaddr.start),
        paddr: paddr.into(),
        size: vaddr.len(),
        pte,
        allow_huge: true,
        flush: false,
    })
}

/// Returns the translation-table half selected by one virtual address.
///
/// The boot path programs a 48-bit stage-one geometry, so bit 47 selects the
/// `TTBR0` (0) or `TTBR1` (1) table.
fn ttbr_half(vaddr: usize) -> usize {
    (vaddr >> 47) & 1
}

/// Rejects a window that crosses the half boundary or overlaps another one.
fn validate_windows(
    image: &Range<usize>,
    cpu_area: &Range<usize>,
    image_alias: &Range<usize>,
    cpu_alias: &Range<usize>,
) -> PagingResult {
    let windows = [image, cpu_area, image_alias, cpu_alias];
    for (index, window) in windows.iter().enumerate() {
        if window.is_empty() {
            return Err(PagingError::invalid_range(
                "empty secondary transition window",
            ));
        }
        let expected = usize::from(index >= 2);
        if ttbr_half(window.start) != expected || ttbr_half(window.end - 1) != expected {
            return Err(PagingError::invalid_range(
                "secondary transition window crosses the TTBR0/TTBR1 boundary",
            ));
        }
    }
    for (index, window) in windows.iter().enumerate() {
        for other in windows.iter().skip(index + 1) {
            if window.start < other.end && other.start < window.end {
                return Err(PagingError::invalid_range(
                    "secondary transition windows overlap",
                ));
            }
        }
    }
    Ok(())
}
