//! Temporary x86 mappings for firmware callbacks during SetVirtualAddressMap.

use core::ops::Range;

use efi_boot::RawBootMemoryMap;
use ranges_ext::RangeOp;
use uefi::{Status, boot::MemoryType};
use x86::controlregs::{cr3, cr3_write};

use crate::{
    consts::PAGE_SIZE,
    mem::{
        self, MemoryMap,
        mmu::{ArchPageTable, MappingPlan},
        ram::{self, Ram},
    },
    source::efi::{entry::finish_firmware_handoff, exit::ExitedBootServices},
};

const ROOT_MASK: u64 = !(PAGE_SIZE as u64 - 1);
const HALF_ROOT: usize = PAGE_SIZE / size_of::<u64>() / 2;

pub(crate) struct Transition {
    scratch: Range<usize>,
}

impl Transition {
    /// Size the temporary root against the same map key as the final plan.
    pub(crate) fn plan(
        map: &RawBootMemoryMap<'_>,
        inventory: &MemoryMap,
        mappings: &MappingPlan,
    ) -> Result<Self, Status> {
        let frames = mappings
            .runtime_aliases()
            .try_fold(1usize, |total, config| {
                let count = ArchPageTable::<Ram>::mapping_table_frames(&config)
                    .map_err(|_| Status::UNSUPPORTED)?;
                total.checked_add(count).ok_or(Status::OUT_OF_RESOURCES)
            })?;
        let size = frames
            .checked_mul(PAGE_SIZE)
            .ok_or(Status::OUT_OF_RESOURCES)?;
        // BootServicesData and LoaderData may still contain the live stack and
        // page tables. Use only conventional pages also free in the kernel plan.
        for descriptor in map.entries().filter(|d| d.ty == MemoryType::CONVENTIONAL) {
            let base = descriptor.phys_start as usize;
            let limit = base + descriptor.page_count as usize * PAGE_SIZE;
            for region in inventory
                .iter()
                .filter(|r| r.memory_type == mem::MemoryType::Free)
            {
                let start = region
                    .physical_start
                    .max(base)
                    .max(PAGE_SIZE)
                    .checked_next_multiple_of(PAGE_SIZE)
                    .ok_or(Status::COMPROMISED_DATA)?;
                let end = region.range().end.min(limit);
                if end.saturating_sub(start) >= size {
                    return Ok(Self {
                        scratch: start..start + size,
                    });
                }
            }
        }
        Err(Status::OUT_OF_RESOURCES)
    }
}

/// # Safety
/// Called once on the boot CPU after ExitBootServices. Four-level firmware
/// paging must identity-map its PML4, the boot image and conventional RAM.
pub(super) unsafe fn convert(exited: ExitedBootServices) -> crate::entry::PrimaryBootPlan {
    ax_cpu::interrupt::disable_irqs();
    // No permanent allocations have started. The final plan reinitializes Ram
    // after this table and all its translations have been retired.
    ram::init(exited.transition.scratch.clone());
    let mut table = mem::mmu::new_boot_table();
    for alias in exited.plan.memory.mappings.runtime_aliases() {
        table.map(&alias).expect("preflighted EFI runtime alias");
    }
    // SAFETY: the boot CPU is at CPL0, still on the firmware's four-level root.
    let original = unsafe { cr3() };
    let source = (original & ROOT_MASK) as *const u64;
    assert!(!source.is_null(), "firmware changed to a null PML4");
    let root = table.root_paddr().as_usize();
    let target = root as *mut u64;
    // Borrow only the identity half for the running firmware, code and stack.
    // SAFETY: the live PML4 is identity mapped. Hardware can update accessed
    // bits. The private root has no lower entries and is not yet active.
    unsafe {
        for index in 0..HALF_ROOT {
            target.add(index).write(source.add(index).read_volatile());
        }
        // The private runtime mappings can contain NX leaves. The kernel
        // requires NX-capable hardware and keeps NXE enabled after conversion.
        ax_cpu::boot::enable_execute_disable();
        cr3_write(root as u64 | (original & !ROOT_MASK));
        ax_cpu::mmu::flush_tlb(None);
    }
    let plan = finish_firmware_handoff(exited);
    // SAFETY: the firmware root is still live. Detach its borrowed subtrees
    // before PageTable::drop walks the owned high half.
    unsafe {
        cr3_write(original);
        ax_cpu::mmu::flush_tlb(None);
        target.write_bytes(0, HALF_ROOT);
    }
    drop(table);
    plan
}
