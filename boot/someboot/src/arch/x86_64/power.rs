use core::{arch::global_asm, hint::spin_loop, num::NonZeroU64};

use x86::msr::{
    IA32_APIC_BASE, IA32_X2APIC_APICID, IA32_X2APIC_ESR, IA32_X2APIC_ICR, rdmsr, wrmsr,
};

use crate::{mem::phys_to_virt, power::CpuOnError, smp::PerCpuMeta};

pub const AP_TRAMPOLINE_PADDR: usize = 0x8000;
const AP_TRAMPOLINE_VECTOR: u8 = (AP_TRAMPOLINE_PADDR >> 12) as u8;
const AP_TRAMPOLINE_SIZE: usize = crate::consts::PAGE_SIZE;
const AP_TRAMPOLINE_END: usize = AP_TRAMPOLINE_PADDR
    .checked_add(AP_TRAMPOLINE_SIZE)
    .expect("AP trampoline page must fit in physical address space");
const AP_GDT_SIZE: usize = size_of::<[u64; 3]>();
pub(super) const AP_TRAMPOLINE_MAPPING: crate::mem::MemoryMapping =
    crate::mem::MemoryMapping::Mapped {
        cache: crate::mem::MemoryCache::Normal,
        writable: true,
        executable: true,
    };

const LAPIC_REG_ESR: u32 = 0x280;
const LAPIC_REG_ICR_LOW: u32 = 0x300;
const LAPIC_REG_ICR_HIGH: u32 = 0x310;
const ICR_DELIVERY_PENDING: u32 = 1 << 12;
const IPI_DELIVERY_WAIT_SPINS: usize = 1_000_000;
const IA32_APIC_BASE_X2APIC_ENABLE: u64 = 1 << 10;

// INIT IPI (level-triggered): assert then deassert.
const ICR_INIT_ASSERT: u32 = 0x0000_c500;
const ICR_INIT_DEASSERT: u32 = 0x0000_8500;
// STARTUP IPI, matching Linux APIC_DM_STARTUP. Edge-triggered delivery does
// not carry the level-assert bit used by INIT.
const ICR_STARTUP_BASE: u32 = 0x0000_0600;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ApicMode {
    XApic,
    X2Apic,
}

global_asm!(
    r#"
    .section .text.ap_trampoline, "ax"
    .balign 16
    .global __x86_ap_trampoline_start
    .global __x86_ap_trampoline_end
    .global __x86_ap_long_mode
    .global __x86_ap_gdt
    .global __x86_ap_gdt_ptr_base
    .global __x86_ap_ljmp_ptr_offset
    .global __x86_ap_trampoline_cr3
    .global __x86_ap_trampoline_stack
    .global __x86_ap_trampoline_arg
    .global __x86_ap_trampoline_entry
__x86_ap_trampoline_start:
    .code16
    cli
    cld
    movw %cs, %ax
    movw %ax, %ds
    movw %ax, %ss
    movw $0x7000, %sp

    lgdt (__x86_ap_gdt_ptr - __x86_ap_trampoline_start)

    # Enable PAE plus OS-managed FXSAVE/SSE state before entering long mode.
    movl %cr4, %eax
    orl $0x620, %eax
    movl %eax, %cr4

    movl (__x86_ap_trampoline_cr3 - __x86_ap_trampoline_start), %eax
    movl %eax, %cr3

    # Enable EFER.LME and EFER.NXE before CR0.PG activates the BSP's NX mappings.
    movl $0xC0000080, %ecx
    rdmsr
    orl $0x00000900, %eax
    wrmsr

    # Install the same complete kernel CR0 state as the boot CPU. WP makes
    # supervisor user-copy honor read-only COW PTEs, and the exact write clears
    # reset-time CD/NW instead of carrying disabled caches into the runtime.
    movl ${kernel_cr0_state}, %eax
    movl %eax, %cr0

    ljmpl *(__x86_ap_ljmp_ptr - __x86_ap_trampoline_start)

    .code64
__x86_ap_long_mode:
    movw $0x10, %ax
    movw %ax, %ds
    movw %ax, %es
    movw %ax, %ss
    movw %ax, %fs
    movw %ax, %gs

    movq __x86_ap_trampoline_stack(%rip), %rsp
    movq __x86_ap_trampoline_arg(%rip), %rdi
    movq __x86_ap_trampoline_entry(%rip), %rax
    # Match the SysV C entry stack alignment without returning to the trampoline.
    pushq $0
    jmp *%rax

    .balign 8
__x86_ap_ljmp_ptr:
__x86_ap_ljmp_ptr_offset:
    .long 0
    .word 0x08

    .balign 8
__x86_ap_gdt_ptr:
    .word {gdt_limit}
__x86_ap_gdt_ptr_base:
    .long 0

    .balign 8
__x86_ap_gdt:
    .quad 0x0000000000000000
    .quad 0x00af9a000000ffff
    .quad 0x00af92000000ffff

    .balign 8
__x86_ap_trampoline_cr3:
    .quad 0
__x86_ap_trampoline_stack:
    .quad 0
__x86_ap_trampoline_arg:
    .quad 0
__x86_ap_trampoline_entry:
    .quad 0
__x86_ap_trampoline_end:
"#,
    kernel_cr0_state = const ax_cpu::boot::KERNEL_CR0_STATE,
    gdt_limit = const AP_GDT_SIZE - 1,
    options(att_syntax)
);

unsafe extern "C" {
    static __x86_ap_trampoline_start: u8;
    static __x86_ap_trampoline_end: u8;
    static __x86_ap_long_mode: u8;
    static __x86_ap_gdt: u8;
    static __x86_ap_gdt_ptr_base: u8;
    static __x86_ap_ljmp_ptr_offset: u8;
    static __x86_ap_trampoline_cr3: u8;
    static __x86_ap_trampoline_stack: u8;
    static __x86_ap_trampoline_arg: u8;
    static __x86_ap_trampoline_entry: u8;
}

fn current_apic_id() -> usize {
    match current_apic_mode() {
        ApicMode::X2Apic => unsafe { rdmsr(IA32_X2APIC_APICID) as usize },
        ApicMode::XApic => x86::cpuid::CpuId::new()
            .get_feature_info()
            .map(|info| info.initial_local_apic_id() as usize)
            .unwrap_or(0),
    }
}

/// The trampoline loads CR3 through EAX before entering long mode.
pub(crate) fn ap_boot_cr3(root_paddr: usize) -> Option<u32> {
    u32::try_from(root_paddr).ok()
}

pub(crate) fn kick_secondary_cpu(
    apic_id: usize,
    entry: usize,
    arg: usize,
    tsc_hz: NonZeroU64,
) -> Result<(), CpuOnError> {
    if apic_id == current_apic_id() {
        return Err(CpuOnError::AlreadyOn);
    }
    let apic_id = u32::try_from(apic_id).map_err(|_| CpuOnError::InvalidParameters)?;
    let meta = unsafe { &*(phys_to_virt(arg) as *const PerCpuMeta) };
    let cr3 = ap_boot_cr3(meta.boot_table_paddr).ok_or_else(|| {
        CpuOnError::Other(anyhow::anyhow!(
            "x86 AP startup requires <4G CR3, got {:#x}",
            meta.boot_table_paddr
        ))
    })?;

    // A single-CPU plan does not own the trampoline. Never write to a
    // firmware reservation if AP start is requested without a matching grant.
    if !crate::mem::memory_map().iter().any(|region| {
        region.memory_type == crate::mem::MemoryType::BootData
            && region.mapping == AP_TRAMPOLINE_MAPPING
            && region.physical_start <= AP_TRAMPOLINE_PADDR
            && region
                .physical_start
                .checked_add(region.size_in_bytes)
                .is_some_and(|end| AP_TRAMPOLINE_END <= end)
    }) {
        return Err(CpuOnError::InvalidParameters);
    }
    let entry_virt = crate::mem::__kimage_va(entry) as usize;
    prepare_trampoline(
        cr3,
        meta.stack_top_virt as u64,
        arg as u64,
        entry_virt as u64,
    )
    .ok_or(CpuOnError::InvalidParameters)?;

    send_ipi(apic_id, ICR_INIT_ASSERT)?;
    delay_us(10_000, tsc_hz);
    send_ipi(apic_id, ICR_INIT_DEASSERT)?;
    delay_us(200, tsc_hz);
    send_ipi(apic_id, ICR_STARTUP_BASE | AP_TRAMPOLINE_VECTOR as u32)?;
    delay_us(200, tsc_hz);
    send_ipi(apic_id, ICR_STARTUP_BASE | AP_TRAMPOLINE_VECTOR as u32)?;
    Ok(())
}

fn delay_us(us: u64, tsc_hz: NonZeroU64) {
    let start = ax_cpu::timer::read_counter();
    let target = ((tsc_hz.get() as u128 * us as u128) / 1_000_000).max(1) as u64;
    while ax_cpu::timer::read_counter().wrapping_sub(start) < target {
        spin_loop();
    }
}

fn prepare_trampoline(cr3: u32, stack: u64, arg: u64, entry: u64) -> Option<()> {
    use core::ptr::addr_of;

    let src = addr_of!(__x86_ap_trampoline_start);
    let end = addr_of!(__x86_ap_trampoline_end);
    let len = end.addr().checked_sub(src.addr())?;
    if !(1..=AP_TRAMPOLINE_SIZE).contains(&len) {
        return None;
    }

    let offset = |sym: *const u8, width: usize| {
        let off = sym.addr().checked_sub(src.addr())?;
        (off.checked_add(width)? <= len).then_some(off)
    };
    let target = |sym, width| {
        let addr = AP_TRAMPOLINE_PADDR.checked_add(offset(sym, width)?)?;
        u32::try_from(addr).ok()
    };
    let gdt_base = target(addr_of!(__x86_ap_gdt), AP_GDT_SIZE)?;
    let long_mode = target(addr_of!(__x86_ap_long_mode), 1)?;
    let gdt_slot = offset(addr_of!(__x86_ap_gdt_ptr_base), size_of::<u32>())?;
    let jump_slot = offset(addr_of!(__x86_ap_ljmp_ptr_offset), size_of::<u32>())?;
    let cr3_slot = offset(addr_of!(__x86_ap_trampoline_cr3), size_of::<u64>())?;
    let stack_slot = offset(addr_of!(__x86_ap_trampoline_stack), size_of::<u64>())?;
    let arg_slot = offset(addr_of!(__x86_ap_trampoline_arg), size_of::<u64>())?;
    let entry_slot = offset(addr_of!(__x86_ap_trampoline_entry), size_of::<u64>())?;

    let dst = phys_to_virt(AP_TRAMPOLINE_PADDR);
    dst.addr().checked_add(len)?;
    // SAFETY: the assembly labels bound a readable image disjoint from the reserved
    // writable SIPI page. The startup owner has exclusive access before INIT/SIPI.
    // Each unaligned write fits entirely within the checked copy length.
    unsafe {
        core::ptr::copy_nonoverlapping(src, dst, len);
        dst.add(gdt_slot).cast::<u32>().write_unaligned(gdt_base);
        dst.add(jump_slot).cast::<u32>().write_unaligned(long_mode);
        dst.add(cr3_slot)
            .cast::<u64>()
            .write_unaligned(u64::from(cr3));
        dst.add(stack_slot).cast::<u64>().write_unaligned(stack);
        dst.add(arg_slot).cast::<u64>().write_unaligned(arg);
        dst.add(entry_slot).cast::<u64>().write_unaligned(entry);
    }
    ax_cpu::barrier::data_fence();
    Some(())
}

fn lapic_base() -> *mut u8 {
    let base = (unsafe { rdmsr(IA32_APIC_BASE) } as usize) & !(crate::mem::page_size() - 1);
    phys_to_virt(base)
}

unsafe fn lapic_write(offset: u32, value: u32) {
    let ptr = unsafe { lapic_base().add(offset as usize) }.cast::<u32>();
    unsafe {
        ptr.write_volatile(value);
    }
}

unsafe fn lapic_read(offset: u32) -> u32 {
    let ptr = unsafe { lapic_base().add(offset as usize) }.cast::<u32>();
    unsafe { ptr.read_volatile() }
}

fn current_apic_mode() -> ApicMode {
    let base = unsafe { rdmsr(IA32_APIC_BASE) };
    if base & IA32_APIC_BASE_X2APIC_ENABLE != 0 {
        ApicMode::X2Apic
    } else {
        ApicMode::XApic
    }
}

fn xapic_destination(apic_id: u32) -> Result<u32, CpuOnError> {
    let dest = u8::try_from(apic_id).map_err(|_| CpuOnError::InvalidParameters)?;
    Ok(u32::from(dest) << 24)
}

fn x2apic_icr(apic_id: u32, icr_low: u32) -> u64 {
    (u64::from(apic_id) << 32) | u64::from(icr_low)
}

fn send_ipi(apic_id: u32, icr_low: u32) -> Result<(), CpuOnError> {
    match current_apic_mode() {
        ApicMode::X2Apic => send_x2apic_ipi(x2apic_icr(apic_id, icr_low)),
        ApicMode::XApic => send_xapic_ipi(xapic_destination(apic_id)?, icr_low),
    }
}

fn send_xapic_ipi(destination: u32, icr_low: u32) -> Result<(), CpuOnError> {
    unsafe {
        lapic_write(LAPIC_REG_ESR, 0);
        lapic_write(LAPIC_REG_ESR, 0);
        lapic_write(LAPIC_REG_ICR_HIGH, destination);
        lapic_write(LAPIC_REG_ICR_LOW, icr_low);
    }
    wait_xapic_delivery()
}

fn send_x2apic_ipi(icr: u64) -> Result<(), CpuOnError> {
    unsafe {
        wrmsr(IA32_X2APIC_ESR, 0);
        wrmsr(IA32_X2APIC_ESR, 0);
        wrmsr(IA32_X2APIC_ICR, icr);
    }
    wait_x2apic_delivery()
}

fn wait_xapic_delivery() -> Result<(), CpuOnError> {
    for _ in 0..IPI_DELIVERY_WAIT_SPINS {
        if unsafe { lapic_read(LAPIC_REG_ICR_LOW) } & ICR_DELIVERY_PENDING == 0 {
            return Ok(());
        }
        spin_loop();
    }
    Err(CpuOnError::Other(anyhow::anyhow!(
        "timeout waiting xAPIC IPI delivery"
    )))
}

fn wait_x2apic_delivery() -> Result<(), CpuOnError> {
    for _ in 0..IPI_DELIVERY_WAIT_SPINS {
        if unsafe { rdmsr(IA32_X2APIC_ICR) } & u64::from(ICR_DELIVERY_PENDING) == 0 {
            return Ok(());
        }
        spin_loop();
    }
    Err(CpuOnError::Other(anyhow::anyhow!(
        "timeout waiting x2APIC IPI delivery"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xapic_destination_rejects_high_apic_ids_without_truncation() {
        assert!(matches!(xapic_destination(0xff), Ok(0xff00_0000)));
        assert!(matches!(
            xapic_destination(0x100),
            Err(CpuOnError::InvalidParameters)
        ));
    }

    #[test]
    fn x2apic_icr_encodes_full_destination_id() {
        let icr = x2apic_icr(0x1234_5678, ICR_STARTUP_BASE | AP_TRAMPOLINE_VECTOR as u32);

        assert_eq!(icr >> 32, 0x1234_5678);
        assert_eq!(icr as u32, ICR_STARTUP_BASE | AP_TRAMPOLINE_VECTOR as u32);
    }

    #[test]
    fn startup_ipi_matches_linux_edge_triggered_delivery_mode() {
        const ICR_LEVEL_ASSERT: u32 = 1 << 14;

        assert_eq!(ICR_STARTUP_BASE, 0x600);
        assert_eq!(ICR_STARTUP_BASE & ICR_LEVEL_ASSERT, 0);
    }

    #[test]
    fn kernel_cr0_state_matches_linux_boot_state() {
        assert_eq!(ax_cpu::boot::KERNEL_CR0_STATE, 0x8005_0033);
    }
}
