//! Permanent roots retained for the AArch64 address-space transitions.
//!
//! `MappingPlan::build` builds one wide boot root. It covers every boot
//! RAM range, the kernel image in both address forms, the optional debug UART
//! and the CPU-local areas, and nothing rewrites those mappings afterwards, so
//! the frames stay reserved for the whole boot. That root is a boot-time
//! statement about what the boot CPU had to touch; it is not a licence for a
//! later CPU to inherit the same view.
//!
//! This module keeps two further roots. `TransitionPlan::install` builds them
//! once on the boot CPU while the boot RAM allocator is the only allocator and
//! before the boot table arena is finalized, so the frames it
//! allocates become reserved boot data and survive the whole boot:
//!
//! * an empty EL1 lower-half root. Every EL1 CPU installs it in `TTBR0_EL1`
//!   once it runs at its final virtual address, so a stale low address can no
//!   longer be resolved through firmware memory at physical address zero. It
//!   stays installed until the runtime installs a user address space;
//! * a minimal secondary transition root. A secondary CPU loads it from its
//!   immutable boot record, enables translation and reaches its final entry
//!   with it. The trampoline installs that one root in both EL1 registers, so
//!   every window below must own a distinct 48-bit index; only the empty root
//!   replaces `TTBR0_EL1` once the high entry runs.
//!
//! The minimal root maps only permanently reserved pages: the exact kernel
//! image range and the exact CPU-area range, each in identity form for the
//! low program counter, low boot stack and low metadata reads, and in its own
//! high alias for the terminal jump to the final entry and stack.
//!
//! Allocation belongs to that early construction, not to the transition. A CPU
//! that enabled translation with the minimal root has no retained page for the
//! console, a lock, the heap, allocatable RAM, firmware tables, the initramfs
//! or any device, so the window between enabling translation and the final
//! kernel root stays silent and touches only the two windows above. A caller
//! that needs anything else must stop instead of widening this mapping.

use core::ops::Range;

use page_table_generic::{MapConfig, PagingError, PagingResult, VirtAddr};

#[cfg(not(feature = "hv"))]
use crate::arch::elx::set_user_table;
use crate::{
    arch::elx::{flush_tlb, set_kernal_table},
    boot_cell::BootCell,
    mem::{
        MemoryCache, PageTableInfo, PteConfig, cpu_area_phys_to_virt,
        mmu::{ArchPageTable, new_boot_table},
        phys_to_virt,
        ram::Ram,
    },
    smp::PerCpuMeta,
};

/// Ordinary coherent boot memory, matching the boot root's RAM leaves.
const NORMAL: PteConfig = PteConfig {
    read: true,
    writable: true,
    executable: true,
    lower: false,
    dirty: false,
    global: false,
    cache: MemoryCache::Normal,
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

/// Freeze the same four windows for boot arena sizing and installation.
#[derive(Debug)]
pub(crate) struct TransitionPlan([MapConfig<PteConfig>; 4]);

impl TransitionPlan {
    pub(crate) fn frames(&self) -> PagingResult<usize> {
        // The transition root is permanent. EL1 also needs an empty TTBR0.
        let roots = 1usize + usize::from(!cfg!(feature = "hv"));
        self.0.iter().try_fold(roots, |total, config| {
            let children = ArchPageTable::<Ram>::mapping_table_frames(config)?;
            total
                .checked_add(children)
                .ok_or_else(|| PagingError::address_overflow("secondary table budget"))
        })
    }

    pub(crate) fn install(self) -> PagingResult {
        #[cfg(not(feature = "hv"))]
        publish_root(&EMPTY_LOWER_ROOT, new_boot_table());
        let mut table = new_boot_table();
        for config in &self.0 {
            table.map(config)?;
        }
        publish_root(&TRANSITION_ROOT, table);
        Ok(())
    }
}

/// Physical address of the empty EL1 lower-half root.
#[cfg(not(feature = "hv"))]
pub(crate) fn empty_lower_root_paddr() -> usize {
    root_paddr(&EMPTY_LOWER_ROOT)
}

/// Selects the minimal transition root, when it replaces the boot root.
///
/// `None` keeps the boot root, which is still the address space later CPUs run
/// in when the primary installed no distinct final root.
pub(crate) fn secondary_boot_root(boot_table: usize, final_table: usize) -> Option<usize> {
    let minimal = root_paddr(&TRANSITION_ROOT);
    (minimal != 0 && final_table != 0 && final_table != boot_table && final_table != minimal)
        .then_some(minimal)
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

/// Only the kernel image and CPU-local data can be touched by the trampoline.
pub(crate) fn plan(inputs: &crate::mem::mmu::MappingInputs<'_>) -> PagingResult<TransitionPlan> {
    let image = inputs.kernel.clone();
    let cpu_area = inputs.percpu.clone();
    let image_alias = alias_range(
        "secondary kernel image alias",
        inputs.kernel_va,
        image.len(),
    )?;
    let cpu_alias = alias_range(
        "secondary CPU-area alias",
        cpu_area_phys_to_virt(cpu_area.start) as usize,
        cpu_area.len(),
    )?;
    // The selector only states the EL convention: EL1 reaches the aliases
    // through a sign-extended address and EL2 keeps one zero-extended 48-bit
    // root. It does not separate the windows, because the trampoline installs
    // this same root in both EL1 registers.
    let identity_selector = 0;
    #[cfg(not(feature = "hv"))]
    let alias_selector = VA_SIGN_EXTENDED_SELECTOR;
    #[cfg(feature = "hv")]
    let alias_selector = identity_selector;
    validate_windows([
        (&image, identity_selector),
        (&cpu_area, identity_selector),
        (&image_alias, alias_selector),
        (&cpu_alias, alias_selector),
    ])?;

    // Use the same normal memory attributes as the wide boot root.
    let window = |vaddr: Range<usize>, paddr: usize| MapConfig {
        vaddr: VirtAddr::from_usize(vaddr.start),
        paddr: paddr.into(),
        size: vaddr.len(),
        pte: NORMAL,
        allow_huge: true,
        flush: false,
    };
    Ok(TransitionPlan([
        window(image.clone(), image.start),
        window(cpu_area.clone(), cpu_area.start),
        window(image_alias, image.start),
        window(cpu_alias, cpu_area.start),
    ]))
}

fn alias_range(what: &'static str, start: usize, size: usize) -> PagingResult<Range<usize>> {
    let end = start
        .checked_add(size)
        .ok_or_else(|| PagingError::address_overflow(what))?;
    Ok(start..end)
}

/// Stage-one table selector carried by the top sixteen virtual-address bits.
///
/// The boot path programs `T0SZ = T1SZ = 16`, so EL1 resolves a 48-bit index
/// inside the table this selector names: zero-extended addresses in `TTBR0`
/// and sign-extended addresses in `TTBR1`. EL2 has one zero-extended 48-bit
/// root, so its selector always stays zero and a high alias is only logically
/// high. Bit 47 is an index bit inside a table, never the table selector.
const VA_SELECTOR_SHIFT: usize = 48;
/// Mask of the 48-bit index space inside one stage-one table.
const VA_INDEX_MASK: usize = (1 << VA_SELECTOR_SHIFT) - 1;
/// Selector of a sign-extended 48-bit address.
#[cfg(not(feature = "hv"))]
const VA_SIGN_EXTENDED_SELECTOR: usize = 0xffff;

fn selector(vaddr: usize) -> usize {
    vaddr >> VA_SELECTOR_SHIFT
}

/// Rejects a window that leaves its stage-one table or reuses its indexes.
///
/// `init_mmu_secondary` installs this one root in both EL1 registers and EL2
/// walks it as its only root, so a differing selector does not put two windows
/// in different tables: every pair must stay disjoint in the 48-bit index
/// space. The mapper would also reject a conflicting leaf, but stating the
/// windows here keeps a boot with an unexpected virtual-address layout from
/// reaching the transition at all.
fn validate_windows(windows: [(&Range<usize>, usize); 4]) -> PagingResult {
    for (window, expected) in windows {
        if window.is_empty() {
            return Err(PagingError::invalid_range(
                "empty secondary transition window",
            ));
        }
        let last = window.end - 1;
        if selector(window.start) != expected || selector(last) != expected {
            return Err(PagingError::invalid_range(
                "secondary transition window leaves its stage-one table",
            ));
        }
    }
    for (index, (window, _)) in windows.iter().enumerate() {
        for (other, _) in windows.iter().skip(index + 1) {
            if (window.start & VA_INDEX_MASK) <= ((other.end - 1) & VA_INDEX_MASK)
                && (other.start & VA_INDEX_MASK) <= ((window.end - 1) & VA_INDEX_MASK)
            {
                return Err(PagingError::invalid_range(
                    "secondary transition windows share page-table indexes",
                ));
            }
        }
    }
    Ok(())
}
