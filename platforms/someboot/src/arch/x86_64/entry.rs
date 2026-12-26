use super::head::_head;
use crate::{
    entry::PrimaryCpuInitInfo,
    handoff::{
        memory::BootMap,
        protocol::{HandoffRecord, memory_kind},
    },
};

unsafe extern "C" {
    fn __kernel_code_end();
}

#[unsafe(no_mangle)]
pub extern "C" fn kernel_entry() -> ! {
    ax_cpu::interrupt::disable_irqs();
    clear_bss();
    crate::entry::prepare_primary(primary_info(), None);
    enter_with_boot_state(crate::entry::direct_plan())
}

/// x86_64 warm-boot receiver reached from `x86_64_warm_entry`.
///
/// # Safety
/// A trusted loader verified relocation and identity mapping for one CPU with
/// local interrupts masked and `RSP % 16 == 8`. RDI is a valid post-EBS v4
/// `HandoffRecord` and RSI the ACPI 2 RSDP physical address. Only the record and
/// stack may use explicitly pending pages. ACPI tables require permanent
/// reservations. These objects must not overlap the target image
/// or one another; ACPI data referenced by those ranges is readable and
/// immutable within the identity mapping, and the stack remains writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn x86_64_warm_entry_rust(pointer: *const HandoffRecord, rsdp: usize) -> ! {
    ax_cpu::interrupt::disable_irqs();
    clear_bss();
    // SAFETY: the warm entry contract supplies a readable, aligned, immutable
    // record through the identity mapping.
    let record =
        unsafe { HandoffRecord::from_ptr(pointer) }.unwrap_or_else(|_| reject("invalid record"));
    if !record.boot_services_exited() {
        reject("boot services have not exited");
    }
    if record.resource_count != 0 {
        reject("boot resources are unsupported");
    }
    let info = primary_info();
    if record.image.start != info.kernel_start.as_usize() as u64
        || record.image.end() != Some(info.kernel_end.as_usize() as u64)
    {
        reject("target image range mismatch");
    }
    let map = record
        .receiver_map(&[])
        .unwrap_or_else(|_| reject("invalid receiver memory map"));
    let reserved = |start: usize, len: usize| reserved_contains(&map, start, len);
    let storage = crate::boot_resources::PhysicalRange::new(
        pointer as u64,
        size_of::<HandoffRecord>() as u64,
    );
    if !reserved(pointer as usize, size_of::<HandoffRecord>())
        && !(record.pending_transition(storage)
            && map.regions[..map.len].iter().any(|r| {
                r.kind == memory_kind::RECLAIMABLE
                    && r.range.start <= storage.start
                    && r.range.end() >= storage.end()
            }))
    {
        reject("record is not reserved");
    }
    // SAFETY: the loader guarantees mapped, readable retained firmware pages,
    // and `reserved` restricts both tables to the original RESERVED ranges.
    if unsafe { crate::acpi::validate_warm_acpi(rsdp, reserved) }.is_none() {
        reject("invalid ACPI 2.0 RSDP or XSDT");
    }
    let cmdline = record
        .cmdline()
        .unwrap_or_else(|_| reject("invalid command line"));
    // Publish only state that passed validation above.
    // SAFETY: the warm entry runs once on the boot CPU before SMP.
    unsafe {
        crate::handoff::received::remember(record.metadata());
        crate::handoff::received::takeover::mark_warm();
    }
    crate::acpi::set_rsdp(rsdp as *const core::ffi::c_void);
    if record.cmdline_len != 0 {
        crate::cmdline::set_cmdline(cmdline);
    }
    if record.archive.len != 0 {
        let end = record.archive.end().expect("validated archive range");
        // Borrow only the archive bytes; the planner reclaims complete interior pages.
        crate::boot_payload::stage_uefi(record.archive.start as usize, end as usize);
    }
    crate::entry::prepare_primary(info, None);
    // BootReclaimable stays unavailable until complete_boot_takeover.
    crate::handoff::received::restore_inherited_memory_map(&map);
    enter_with_boot_state(crate::entry::direct_plan())
}

/// Checks against the sorted, coalesced receiver map so physical zero and
/// adjacent RESERVED records remain valid, while gaps and other kinds do not.
fn reserved_contains(map: &BootMap, start: usize, len: usize) -> bool {
    if start == 0 || len == 0 {
        return false;
    }
    let Some(end) = start.checked_add(len) else {
        return false;
    };
    let start = start as u64;
    let end = end as u64;
    map.regions[..map.len].iter().any(|region| {
        region.kind == memory_kind::RESERVED
            && region.range.start <= start
            && region.range.end().is_some_and(|limit| limit >= end)
    })
}

fn reject(reason: &str) -> ! {
    crate::entry::abort_boot(format_args!("rejected x86_64 warm boot: {reason}"));
}

pub(super) fn primary_info() -> PrimaryCpuInitInfo {
    PrimaryCpuInitInfo {
        kernel_start: sym_addr!(_head).into(),
        kernel_end: sym_addr!(__kernel_code_end).into(),
        kernel_start_link: crate::consts::VM_LOAD_ADDRESS.into(),
    }
}

pub(super) fn enter_with_boot_state(plan: crate::entry::PrimaryBootPlan) -> ! {
    ax_cpu::interrupt::disable_irqs();
    let memory = crate::entry::execute_primary(plan);
    super::paging::enable_mmu(memory)
}

pub(crate) fn mmu_entry() -> ! {
    super::trap::setup();
    super::trap::init_local();
    crate::prime_entry()
}

/// # Safety
/// The x86 AP trampoline must enter once on the target CPU with its mapped
/// stack, paging enabled, and local IRQs masked. `arg` is the physical address
/// of that CPU's finalized boot record.
pub(crate) unsafe extern "C" fn _secondary_entry(arg: usize) -> ! {
    // SAFETY: the trampoline provides the secondary boot context and record.
    unsafe { crate::entry::secondary_entry(arg) }
}

fn clear_bss() {
    unsafe extern "C" {
        static mut __bss_start: u8;
        static mut __bss_stop: u8;
    }

    let start = core::ptr::addr_of_mut!(__bss_start);
    let end = core::ptr::addr_of_mut!(__bss_stop);
    let len = end as usize - start as usize;
    unsafe {
        core::ptr::write_bytes(start, 0, len);
    }
}

#[cfg(test)]
mod tests {
    use super::{HandoffRecord, memory_kind, reserved_contains};
    use crate::{boot_resources::PhysicalRange, handoff::protocol::MemoryRegion};

    #[test]
    fn warm_reserved_ranges_cover_contiguous_pages() {
        let region = |start, len, kind| MemoryRegion {
            range: PhysicalRange::new(start, len),
            kind,
            ..MemoryRegion::default()
        };
        let mut record = HandoffRecord::empty();
        record.memory_map[..4].copy_from_slice(&[
            region(0x1000, 0x1000, memory_kind::RESERVED),
            region(0, 0x1000, memory_kind::RESERVED),
            region(0x2000, 0x1000, memory_kind::FREE),
            region(0x4000, 0x1000, memory_kind::RESERVED),
        ]);
        record.memory_map_len = 4;
        let map = record.receiver_map(&[]).unwrap();

        assert!(reserved_contains(&map, 0x100, 0x100));
        assert!(reserved_contains(&map, 0x0800, 0x1800));
        assert!(!reserved_contains(&map, 0x1000, 0x4000));
        assert!(!reserved_contains(&map, 0x3000, 0x1000));
        assert!(!reserved_contains(&map, 0, 0x1000));
        assert!(!reserved_contains(&map, 0x1000, 0));
        assert!(!reserved_contains(&map, usize::MAX, 1));
    }
}
