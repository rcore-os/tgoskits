//! RISC-V EFI entry and the firmware-owned boot-hart contract.

use core::{arch::naked_asm, ffi::c_void, ptr::NonNull};

use efi_boot::FirmwareBootContext;
use uefi::{Handle, Status};

use crate::source::efi;

pub(super) mod handoff;

/// Enters on a private image stack before touching relocatable Rust state.
///
/// # Safety
///
/// Firmware must call this on its boot hart in S-mode with valid EFI arguments,
/// identity-addressed EFI memory, RV64GC support and a 16-byte-aligned stack.
/// The complete ELF image, including BSS and its private boot stack, must be
/// writable and reserved.
#[unsafe(naked)]
#[unsafe(export_name = "efi_pe_entry")]
#[unsafe(link_section = ".text.efi_pe_entry")]
unsafe extern "efiapi" fn efi_entry(_image_handle: Handle, _system_table: *const c_void) -> Status {
    naked_asm!(
        ".option push",
        ".option norelax",
        // UEFI 2.11 permits identity-mapped firmware page tables. Retain them
        // through Boot Services and SetVirtualAddressMap; they are retired
        // before the early allocator can reuse Boot Services memory.
        // Retain the caller's context so a rejected firmware contract can
        // return an EFI error before taking over interrupts or page tables.
        // The integer context occupies 64 bytes, followed by 32 FP registers
        // and fcsr, rounded up to preserve the firmware's stack alignment.
        "addi sp, sp, -336",
        "sd ra, 0(sp)",
        "sd gp, 8(sp)",
        "sd tp, 16(sp)",
        "sd s0, 24(sp)",
        "sd s1, 32(sp)",
        "sd s2, 40(sp)",
        // Firmware's timer vector may depend on its original scratch state.
        // Keep interrupts masked while replacing the boot CPU's context.
        "csrrci t0, sstatus, 2",
        "sd t0, 56(sp)",
        "csrr t0, sscratch",
        "sd t0, 48(sp)",
        // EFI uses LP64, while the kernel's RV64GC Rust may use FP before
        // runtime initialization. Even FS=Off can retain caller-owned FP
        // values, so save them all before establishing Rust's RNE mode.
        "li t0, 0x6000",
        "csrs sstatus, t0",
        r#"
        .irp reg, 0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31
            fsd f\reg, (64 + 8 * \reg)(sp)
        .endr
        "#,
        "frcsr t0",
        "sd t0, 320(sp)",
        "fscsr zero",
        "mv s2, sp",
        "mv s0, a0",
        "mv s1, a1",
        "lla gp, __global_pointer$",
        "mv tp, zero",
        "lla sp, __cpu0_stack_top",
        "addi sp, sp, -{boot_record_size}",
        // The live stack is part of BSS. Clear the two surrounding ranges,
        // using PC-relative symbols before the first relative relocation.
        "lla t0, __bss_start",
        "lla t1, __cpu0_stack",
        "2:",
        "bgeu t0, t1, 3f",
        "sb zero, 0(t0)",
        "addi t0, t0, 1",
        "j 2b",
        "3:",
        "lla t0, __cpu0_stack_top",
        "lla t1, __bss_stop",
        "4:",
        "bgeu t0, t1, 5f",
        "sb zero, 0(t0)",
        "addi t0, t0, 1",
        "j 4b",
        "5:",
        "call {relocate}",
        "beqz a0, 6f",
        "mv a0, s0",
        "mv a1, s1",
        // Firmware retains stvec, sscratch and its identity mappings until EBS.
        "csrsi sstatus, 2",
        "call {efi_main}",
        "j 7f",
        "6:",
        "li a0, {load_error}",
        "7:",
        // Success enters the kernel permanently. Only pre-takeover errors
        // return here, with firmware's stack and scratch ownership intact.
        "csrci sstatus, 2",
        "mv sp, s2",
        "li t0, 0x6000",
        "csrs sstatus, t0",
        r#"
        .irp reg, 0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31
            fld f\reg, (64 + 8 * \reg)(sp)
        .endr
        "#,
        "ld t0, 320(sp)",
        "fscsr t0",
        "ld t0, 48(sp)",
        "csrw sscratch, t0",
        "ld ra, 0(sp)",
        "ld gp, 8(sp)",
        "ld tp, 16(sp)",
        "ld s0, 24(sp)",
        "ld s1, 32(sp)",
        "ld s2, 40(sp)",
        "ld t0, 56(sp)",
        "addi sp, sp, 336",
        "csrw sstatus, t0",
        "ret",
        ".option pop",
        boot_record_size = const super::boot::STACK_SIZE,
        relocate = sym super::relocate::try_apply,
        load_error = const Status::LOAD_ERROR.0,
        efi_main = sym enter_after_relocation,
    );
}

/// Validates the firmware contract before committing the CPU boot record.
///
/// # Safety
///
/// The naked entry must have initialized BSS and relocations and reserved the
/// primary boot-record slot. EFI retains the supplied handle and system table.
unsafe extern "C" fn enter_after_relocation(
    image_handle: Handle,
    system_table: *const c_void,
) -> Status {
    let Some(system) = NonNull::new(system_table.cast_mut().cast()) else {
        return Status::INVALID_PARAMETER;
    };
    // SAFETY: this EFI invocation uniquely owns the live Boot Services
    // context until it rejects the handoff or takes over from firmware.
    let boot = unsafe { FirmwareBootContext::new(system, image_handle) };
    let hart_id = match efi_boot::riscv64::boot_hart_id(&boot) {
        Ok(hart_id) => hart_id,
        Err(error) => return error.status(),
    };
    efi::tables::find_fdt(&boot.tables());
    let Some(dtb) = crate::fdt::fdt_bytes() else {
        return Status::NOT_FOUND;
    };
    if crate::no_map::checked_memory_tree(dtb).is_err() {
        return Status::COMPROMISED_DATA;
    };
    // SAFETY: the boot context still owns the live firmware output protocol.
    unsafe { efi::console::setup_console(&boot) };
    efi::tables::find_acpi_rsdp(&boot.tables());
    // SAFETY: the boot context owns the firmware's native record.
    if let Err(status) = unsafe { efi::entry::remember_firmware_metadata(&boot) }
        .and_then(|()| efi::entry::prepare_firmware_boot(&boot))
    {
        efi::entry::discard_firmware_boot(&boot);
        return status;
    }
    let image = super::entry::primary_init_info();
    println!("RISC-V64 UEFI kernel entry.");
    let entropy = efi_boot::payload::boot_entropy(&boot);
    crate::entry::prepare_primary(image, entropy);
    println!("Exiting UEFI boot services...");
    let exited = match efi::exit::exit_boot_services(boot, hart_id) {
        Ok(exited) => exited,
        Err((boot, status)) => {
            efi::entry::discard_firmware_boot(&boot);
            return status;
        }
    };
    let plan = efi::entry::finish_firmware_handoff(exited);
    // SAFETY: the wrapper reserves the final linker-stack slot, and neither
    // the boot record nor any CPU-local state has been published previously.
    unsafe { super::boot::initialize_efi_primary(hart_id) };
    super::entry::enter_after_efi_exit(plan)
}
