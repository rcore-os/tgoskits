use core::{arch::naked_asm, mem::offset_of};

use crate::kernel_image::{
    MACHINE_RISCV64, NOTE_DESC_SIZE, NOTE_FLAG_HOT_ENTRY, NOTE_MAGIC, NOTE_NAME_LEN, NOTE_TYPE,
    NOTE_VERSION, RECORD_ABI,
};

core::arch::global_asm!(
    r#"
    .section .kexec.note,"a",@note
    .p2align 2
    .word {note_name_len}
    .word {note_desc_size}
    .word {note_type}
    .asciz "Someboot"
    .p2align 2
    .word {note_magic}
    .short {note_version}
    .short {note_desc_size}
    .short {machine}
    .short {note_flag}
    .quad _kexec_entry_offset
    .word {record_abi}
    "#,
    note_name_len = const NOTE_NAME_LEN,
    note_desc_size = const NOTE_DESC_SIZE,
    note_type = const NOTE_TYPE,
    note_magic = const NOTE_MAGIC,
    note_version = const NOTE_VERSION,
    machine = const MACHINE_RISCV64,
    note_flag = const NOTE_FLAG_HOT_ENTRY,
    record_abi = const RECORD_ABI,
);

use crate::{entry::PrimaryCpuInitInfo, smp::PerCpuMeta};

const RISCV_LINUX_IMAGE_TEXT_OFFSET: usize = 0x20_0000;
const RISCV_LINUX_IMAGE_FLAGS: usize = 0;
const RISCV_LINUX_IMAGE_VERSION: usize = 0x0000_0002;
const RISCV_LINUX_IMAGE_MAGIC: usize = 0x0056_4353_4952;
const RISCV_LINUX_IMAGE_MAGIC2: usize = 0x0543_5352;

const SSTATUS_FS_DIRTY: usize = 0b11 << 13;

#[unsafe(naked)]
#[unsafe(no_mangle)]
#[unsafe(link_section = ".head.text")]
pub unsafe extern "C" fn _head() -> ! {
    naked_asm!(
        ".option push",
        ".option norvc",
        ".option norelax",
        // The RISC-V Image header reserves exactly 8 bytes for code0/code1.
        "2: auipc t0, %pcrel_hi({kernel_entry})",
        "jalr zero, %pcrel_lo(2b)(t0)",
        ".option pop",
        // text_offset
        ".quad {text_offset}",
        // image_size (covers .bss and the CPU0 boot stack, matching Linux _end - _start)
        ".quad __kernel_code_end - _head",
        // flags
        ".quad {flags}",
        // version + reserved
        ".word {version}",
        ".word 0",
        // reserved
        ".quad 0",
        // magic + magic2 + reserved
        ".quad {magic}",
        ".word {magic2}",
        ".word 0",
        kernel_entry = sym kernel_entry,
        text_offset = const RISCV_LINUX_IMAGE_TEXT_OFFSET,
        flags = const RISCV_LINUX_IMAGE_FLAGS,
        version = const RISCV_LINUX_IMAGE_VERSION,
        magic = const RISCV_LINUX_IMAGE_MAGIC,
        magic2 = const RISCV_LINUX_IMAGE_MAGIC2,
    )
}

/// Enters the primary kernel using the RISC-V direct boot ABI.
///
/// # Safety
/// The hart must enter in supervisor mode with paging and interrupts disabled
/// and support the image's target ISA. The kernel image and its startup stack
/// must be mapped by physical address, as must the FDT addressed by `_fdt_addr`.
#[unsafe(naked)]
pub unsafe extern "C" fn kernel_entry(_hart_id: usize, _fdt_addr: usize) -> ! {
    naked_asm!(
        // A previous kernel can leave FS Off. The hard-float target can emit
        // FP instructions as soon as we enter Rust, before runtime CPU setup.
        ".if {has_fp}",
        "li t0, {sstatus_fs_dirty}",
        "csrs sstatus, t0",
        "csrwi fcsr, 0",
        ".endif",
        ".option push",
        ".option norelax",
        "lla gp, __global_pointer$",
        ".option pop",
        "mv t2, a1",
        "lla sp, __cpu0_stack_top",
        "addi sp, sp, -{boot_info_stack_size}",
        "li t0, {abi_magic}",
        "sw t0, {abi_magic_offset}(sp)",
        "li t0, {abi_version}",
        "sh t0, {abi_version_offset}(sp)",
        "li t0, {record_size}",
        "sh t0, {record_size_offset}(sp)",
        "sd a0, {hart_id_offset}(sp)",
        "sd zero, {cpu_meta_paddr_offset}(sp)",
        "sd zero, {early_trap_cause_offset}(sp)",
        "sd zero, {early_trap_pc_offset}(sp)",
        "sd zero, {early_trap_value_offset}(sp)",
        "csrw sscratch, sp",
        "mv tp, zero",
        "mv a0, t2",
        "lla t1, {primary_head_entry}",
        "jr t1",
        has_fp = const cfg!(target_feature = "f") as u8,
        sstatus_fs_dirty = const SSTATUS_FS_DIRTY,
        primary_head_entry = sym primary_head_entry,
        abi_magic = const super::boot::ABI_MAGIC_VALUE,
        abi_version = const super::boot::ABI_VERSION_VALUE,
        record_size = const super::boot::RECORD_SIZE,
        boot_info_stack_size = const super::boot::STACK_SIZE,
        abi_magic_offset = const super::boot::ABI_MAGIC_OFFSET,
        abi_version_offset = const super::boot::ABI_VERSION_OFFSET,
        record_size_offset = const super::boot::RECORD_SIZE_OFFSET,
        hart_id_offset = const super::boot::HART_ID_OFFSET,
        cpu_meta_paddr_offset = const super::boot::CPU_META_PADDR_OFFSET,
        early_trap_cause_offset = const super::boot::EARLY_TRAP_CAUSE_OFFSET,
        early_trap_pc_offset = const super::boot::EARLY_TRAP_PC_OFFSET,
        early_trap_value_offset = const super::boot::EARLY_TRAP_VALUE_OFFSET,
    )
}

fn primary_head_entry(fdt_addr: usize) -> ! {
    super::relocate::apply();
    primary_entry(fdt_addr)
}

/// Hot kexec entry declared by the `Someboot` ELF note.
///
/// `a0` is the hardware hart ID and `a1` the validated handoff window. The
/// outgoing kernel enters with `satp=0` and no warm register state borrowed
/// from its own runtime.
#[unsafe(naked)]
#[unsafe(no_mangle)]
#[unsafe(link_section = ".kexec.entry")]
pub unsafe extern "C" fn _kexec_entry() -> ! {
    naked_asm!(
        // The contract is physical entry with translation disabled. Do it here
        // as well so a sender that still has MMU on cannot silently run the new
        // image under the old address space.
        "csrci sstatus, 2",
        "csrw sie, zero",
        "csrw satp, zero",
        "sfence.vma zero, zero",
        "mv s0, a0",
        "mv s1, a1",
        // Establish gp before the stack `lla`: without `norelax` the stack
        // address may otherwise be relaxed to a gp-relative access first.
        ".option push",
        ".option norelax",
        "lla gp, __global_pointer$",
        ".option pop",
        // Install the same stack-resident CPU boot record the cold entry uses;
        // someboot's early identity and trap paths read it from sscratch.
        "lla sp, __cpu0_stack_top",
        "addi sp, sp, -{boot_info_stack_size}",
        "li t0, {abi_magic}",
        "sw t0, {abi_magic_offset}(sp)",
        "li t0, {abi_version}",
        "sh t0, {abi_version_offset}(sp)",
        "li t0, {record_size}",
        "sh t0, {record_size_offset}(sp)",
        "sd s0, {hart_id_offset}(sp)",
        "sd zero, {cpu_meta_paddr_offset}(sp)",
        "sd zero, {early_trap_cause_offset}(sp)",
        "sd zero, {early_trap_pc_offset}(sp)",
        "sd zero, {early_trap_value_offset}(sp)",
        "csrw sscratch, sp",
        "mv tp, zero",
        // Establish the initial floating-point state before Rust can emit FP.
        "li t0, 0x2000",
        "csrs sstatus, t0",
        "csrw fcsr, zero",
        // Clear BSS before the physical relocation pass: RELATIVE targets in
        // BSS must not be zeroed after the relocations write them. The bounds
        // arrive via PC-relative `lla` (resolved at link time): the GOT slots
        // backing plain symbol reads are themselves only filled by the
        // relocations, so they read as zero before this pass.
        ".option push",
        ".option norelax",
        "lla a0, __bss_start",
        "lla a1, __bss_stop",
        "lla a2, __cpu0_stack",
        "lla a3, __cpu0_stack_top",
        ".option pop",
        "call {clear_bss}",
        "mv a0, s1",
        "call {apply_hot}",
        "bnez a0, 9f",
        "mv a0, s0",
        "mv a1, s1",
        "call {primary}",
        "9:",
        "wfi",
        "j 9b",
        apply_hot = sym super::relocate::apply_hot,
        clear_bss = sym clear_bss_ranges,
        primary = sym kexec_primary,
        abi_magic = const super::boot::ABI_MAGIC_VALUE,
        abi_version = const super::boot::ABI_VERSION_VALUE,
        record_size = const super::boot::RECORD_SIZE,
        boot_info_stack_size = const super::boot::STACK_SIZE,
        abi_magic_offset = const super::boot::ABI_MAGIC_OFFSET,
        abi_version_offset = const super::boot::ABI_VERSION_OFFSET,
        record_size_offset = const super::boot::RECORD_SIZE_OFFSET,
        hart_id_offset = const super::boot::HART_ID_OFFSET,
        cpu_meta_paddr_offset = const super::boot::CPU_META_PADDR_OFFSET,
        early_trap_cause_offset = const super::boot::EARLY_TRAP_CAUSE_OFFSET,
        early_trap_pc_offset = const super::boot::EARLY_TRAP_PC_OFFSET,
        early_trap_value_offset = const super::boot::EARLY_TRAP_VALUE_OFFSET,
    )
}

fn kexec_primary(_hart_id: usize, boot_info_paddr: usize) -> ! {
    early_trap_init();
    // SBI output does not depend on the FDT, so a rejected record can still be
    // diagnosed before any platform discovery runs.
    <<super::Arch as crate::ArchTrait>::Console as crate::console::ArchConsoleOps>::init();
    // SAFETY: the outgoing kernel guarantees a readable, aligned, immutable
    // two-page handoff window at this physical address.
    if let Err(error) = unsafe { crate::kexec::receive(boot_info_paddr) } {
        crate::entry::abort_boot(format_args!("invalid kexec handoff record: {error}"));
    }
    println!("RISC-V64 kexec entry.");
    primary_init()
}

fn primary_entry(fdt_addr: usize) -> ! {
    clear_bss();
    early_trap_init();
    unsafe {
        crate::fdt::FDT_ADDR = fdt_addr;
    }

    <<super::Arch as crate::ArchTrait>::Console as crate::console::ArchConsoleOps>::init();
    println!("RISC-V64 SBI kernel entry.");

    primary_init()
}

#[cfg(efi)]
pub(super) fn enter_after_efi_exit(plan: crate::entry::PrimaryBootPlan) -> ! {
    let _ = super::sbi::set_timer(u64::MAX);
    <<super::Arch as crate::ArchTrait>::Console as crate::console::ArchConsoleOps>::init();
    let memory = crate::entry::execute_primary(plan);
    super::initialize_timebase();
    super::paging::enable_mmu(memory)
}

fn primary_init() -> ! {
    let memory = crate::entry::primary_init_early(primary_init_info());
    super::initialize_timebase();
    super::paging::enable_mmu(memory)
}

pub(super) fn primary_init_info() -> PrimaryCpuInitInfo {
    PrimaryCpuInitInfo {
        kernel_start: ext_sym_addr!(_head).into(),
        kernel_end: ext_sym_addr!(__kernel_code_end).into(),
        kernel_start_link: crate::consts::VM_LOAD_ADDRESS.into(),
    }
}

/// Re-establishes the standard global pointer after entering the high virtual
/// mapping, before any shared Rust code observes the new address space.
///
/// # Safety
///
/// The caller must jump here only after mapping this function and
/// `__global_pointer$` at their linked virtual addresses and installing a
/// valid virtual kernel stack.
#[unsafe(naked)]
pub(crate) unsafe extern "C" fn mmu_entry() -> ! {
    naked_asm!(
        ".option push",
        ".option norelax",
        "lla gp, __global_pointer$",
        ".option pop",
        "lla t0, {mmu_entry_rust}",
        "jr t0",
        mmu_entry_rust = sym mmu_entry_rust,
    )
}

fn mmu_entry_rust() -> ! {
    super::relocate::reset_hot();
    super::trap::setup();
    crate::prime_entry()
}

/// Re-establishes `gp` on the secondary CPU's high virtual mapping and then
/// tail-calls the shared secondary entry in `a1` with its metadata argument
/// recovered from the boot record in `a0`.
///
/// # Safety
///
/// The caller must provide mapped linked addresses, a valid virtual kernel
/// stack, the mapped boot record in `a0`, and the shared entry address in `a1`.
#[unsafe(naked)]
pub(crate) unsafe extern "C" fn secondary_mmu_entry(
    _cpu_boot_info_paddr: usize,
    _entry: usize,
) -> ! {
    naked_asm!(
        ".option push",
        ".option norelax",
        "lla gp, __global_pointer$",
        ".option pop",
        "ld a0, {cpu_meta_offset}(a0)",
        "jr a1",
        cpu_meta_offset = const super::boot::CPU_META_PADDR_OFFSET,
    )
}

unsafe extern "C" {
    fn __kernel_code_end();
    fn __bss_start();
    fn __bss_stop();
    fn __cpu0_stack();
    fn __cpu0_stack_top();
}

#[unsafe(naked)]
unsafe extern "C" fn secondary_early_trap() -> ! {
    naked_asm!(
        "csrr t3, sscratch",
        "csrr t0, scause",
        "csrr t1, sepc",
        "csrr t2, stval",
        "sd t0, {early_trap_cause_offset}(t3)",
        "sd t1, {early_trap_pc_offset}(t3)",
        "sd t2, {early_trap_value_offset}(t3)",
        "1:",
        "j 1b",
        early_trap_cause_offset = const super::boot::EARLY_TRAP_CAUSE_OFFSET,
        early_trap_pc_offset = const super::boot::EARLY_TRAP_PC_OFFSET,
        early_trap_value_offset = const super::boot::EARLY_TRAP_VALUE_OFFSET,
    )
}

#[unsafe(naked)]
pub(crate) unsafe extern "C" fn _secondary_entry(_hartid: usize, _cpu_meta_paddr: usize) -> ! {
    naked_asm!(
        "csrci sstatus, 2",
        "csrw sie, zero",
        ".option push",
        ".option norelax",
        "lla gp, __global_pointer$",
        ".option pop",
        "mv t2, a1",
        "ld sp, {stack_top_offset}(t2)",
        "addi sp, sp, -{boot_info_stack_size}",
        "li t0, {abi_magic}",
        "sw t0, {abi_magic_offset}(sp)",
        "li t0, {abi_version}",
        "sh t0, {abi_version_offset}(sp)",
        "li t0, {record_size}",
        "sh t0, {record_size_offset}(sp)",
        "sd a0, {hart_id_offset}(sp)",
        "sd t2, {cpu_meta_paddr_offset}(sp)",
        "sd zero, {early_trap_cause_offset}(sp)",
        "sd zero, {early_trap_pc_offset}(sp)",
        "sd zero, {early_trap_value_offset}(sp)",
        "csrw sscratch, sp",
        "lla t0, {secondary_early_trap}",
        "csrw stvec, t0",
        "mv tp, zero",
        "mv a0, sp",
        "lla t1, {secondary_start}",
        "jr t1",
        secondary_start = sym secondary_start,
        secondary_early_trap = sym secondary_early_trap,
        stack_top_offset = const offset_of!(PerCpuMeta, stack_top),
        abi_magic = const super::boot::ABI_MAGIC_VALUE,
        abi_version = const super::boot::ABI_VERSION_VALUE,
        record_size = const super::boot::RECORD_SIZE,
        boot_info_stack_size = const super::boot::STACK_SIZE,
        abi_magic_offset = const super::boot::ABI_MAGIC_OFFSET,
        abi_version_offset = const super::boot::ABI_VERSION_OFFSET,
        record_size_offset = const super::boot::RECORD_SIZE_OFFSET,
        hart_id_offset = const super::boot::HART_ID_OFFSET,
        cpu_meta_paddr_offset = const super::boot::CPU_META_PADDR_OFFSET,
        early_trap_cause_offset = const super::boot::EARLY_TRAP_CAUSE_OFFSET,
        early_trap_pc_offset = const super::boot::EARLY_TRAP_PC_OFFSET,
        early_trap_value_offset = const super::boot::EARLY_TRAP_VALUE_OFFSET,
    )
}

fn secondary_start(cpu_boot_info_paddr: usize) -> ! {
    super::paging::enable_mmu_secondary(cpu_boot_info_paddr)
}

fn clear_bss() {
    clear_bss_ranges(
        __bss_start as *const () as usize,
        __bss_stop as *const () as usize,
        __cpu0_stack as *const () as usize,
        __cpu0_stack_top as *const () as usize,
    );
}

/// Clears BSS except the live early stack range. The hot entry passes the
/// boundary symbols as arguments from PC-relative `lla` operands because GOT
/// slots are only filled by relocations; the cold path reads the symbols
/// directly after its own relocation pass.
fn clear_bss_ranges(start: usize, end: usize, stack_start: usize, stack_end: usize) {
    clear_bss_range(start, stack_start.min(end));
    clear_bss_range(stack_end.max(start), end);
}

fn clear_bss_range(start: usize, end: usize) {
    if end <= start {
        return;
    }

    unsafe {
        core::ptr::write_bytes(start as *mut u8, 0, end - start);
    }
}

fn early_trap_init() {
    super::disable_local_irqs();
    let _ = super::sbi::set_timer(u64::MAX);

    if crate::consts::VM_LOAD_ADDRESS == crate::consts::KERNEL_LOAD_ADDRESS {
        super::trap::setup();
    }
}
