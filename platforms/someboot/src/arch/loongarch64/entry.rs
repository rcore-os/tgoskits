use core::{arch::naked_asm, ffi::c_void, mem::offset_of};

use crate::{
    ArchTrait, arch::addrspace::*, entry::PrimaryCpuInitInfo, power::CpuOnError, smp::PerCpuMeta,
};

static mut FW_ARG0: usize = 0;
static mut FW_ARG1: usize = 0;
static mut FW_ARG2: usize = 0;

const MAX_SECONDARY_BOOT_ARGS: usize = 256;
const MAX_UBOOT_GO_ARGS: usize = 16;
const MAX_UBOOT_GO_ARG_LEN: usize = 32;
const UHI_FDT_ARG0: usize = usize::MAX - 1;

#[repr(C)]
#[derive(Clone, Copy)]
struct SecondaryBootArg {
    hartid: usize,
    arg: usize,
}

impl SecondaryBootArg {
    const EMPTY: Self = Self {
        hartid: usize::MAX,
        arg: 0,
    };
}

static mut SECONDARY_BOOT_ARGS: [SecondaryBootArg; MAX_SECONDARY_BOOT_ARGS] =
    [SecondaryBootArg::EMPTY; MAX_SECONDARY_BOOT_ARGS];

pub(crate) fn set_secondary_boot_arg(hartid: usize, arg: usize) -> Result<(), CpuOnError> {
    let entries = core::ptr::addr_of_mut!(SECONDARY_BOOT_ARGS).cast::<SecondaryBootArg>();
    for idx in 0..MAX_SECONDARY_BOOT_ARGS {
        let entry = unsafe { entries.add(idx) };
        let stored_hartid = unsafe { (*entry).hartid };
        if stored_hartid == hartid || stored_hartid == usize::MAX {
            unsafe {
                (*entry).hartid = hartid;
                (*entry).arg = arg;
            }
            return Ok(());
        }
    }
    Err(CpuOnError::InvalidParameters)
}

/// Enters the primary kernel with the selected boot context.
///
/// # Safety
/// The image and boot stack must remain allocated and mapped through takeover.
/// A native EFI caller passes a slot containing its runtime context. Its EFI
/// stack and identity mappings remain live until the context is consumed.
/// Direct and inherited boot do not pass a runtime context.
#[unsafe(no_mangle)]
#[unsafe(naked)]
pub unsafe extern "C" fn kernel_entry(
    _efi_boot: usize,
    _cmdline: *const u8,
    _systemtable: *const c_void,
    _runtime_context: usize,
) -> ! {
    naked_asm!(
    // SETUP_DMWINS
"
        li.d        $t0, {CSR_DMW0_INIT} // 0x8
        csrwr       $t0, {LOONGARCH_CSR_DMW0}
        li.d        $t0, {CSR_DMW1_INIT} // 0x9
        csrwr       $t0, {LOONGARCH_CSR_DMW1}
        li.d        $t0, {CSR_DMW2_INIT} // 0x9
        csrwr       $t0, {LOONGARCH_CSR_DMW2}
",
    // JUMP_TO_VIRT_ADDR
"
        li.d        $t0, {CACHE_BASE}
        pcaddi      $t1, 0
	    bstrins.d   $t0, $t1, ({DMW_PABITS} - 1), 0
        jirl        $zero, $t0, 0xc
",

    // Enable PG after jumping into the DMW-mapped address range.
"
        li.w		$t0, 0xb0		    // PLV=0, IE=0, PG=1
        csrwr		$t0, {LOONGARCH_CSR_CRMD}
        li.w		$r12, 0x04		    // PLV=0, PIE=1, PWE=0
        csrwr		$r12, {LOONGARCH_CSR_PRMD}
        li.w		$t0, 0x00		    // FPE=0, SXE=0, ASXE=0, BTE=0
        csrwr		$t0, {LOONGARCH_CSR_EUEN}
",

"
	# UEFI PE loading already zeroed .bss, including the staged payload.
	li.d		$t2, 1
	bne		$a0, $t2, 1f
	bne		$a1, $zero, 1f
	beq		$a2, $zero, 1f
	b		2f
1:
	la.pcrel	$t0, __bss_start		# clear .bss
	la.pcrel	$t1, __bss_stop
3:
	bgeu		$t0, $t1, 2f
	st.d		$zero, $t0, 0
	addi.d		$t0, $t0, {LONGSIZE}
	b		3b
2:
",

"
        la.pcrel	$t0, {fw_arg0}
	st.d		$a0, $t0, 0		# firmware arguments
	la.pcrel	$t0, {fw_arg1}
	st.d		$a1, $t0, 0
	la.pcrel	$t0, {fw_arg2}
	st.d		$a2, $t0, 0
",

"
        la.pcrel    $t0, __cpu0_stack_top
        addi.d      $sp, $t0, 0

        # Enter native Runtime Services on an identity-mapped stack.
        # The final paging entry installs the permanent direct-map stack.
        li.d        $t0, 1
        bne         $a0, $t0, 4f
        bne         $a1, $zero, 4f
        beq         $a2, $zero, 4f
        beq         $a3, $zero, 4f
        bstrpick.d  $sp, $sp, ({DMW_PABITS} - 1), 0
    4:

        ibar        0
        dbar        0
        move        $a0, $a3
        bl          {rust_main}
",

        CSR_DMW0_INIT = const CSR_DMW0_INIT,
        CSR_DMW1_INIT = const CSR_DMW1_INIT,
        CSR_DMW2_INIT = const CSR_DMW2_INIT,
        LOONGARCH_CSR_DMW0 = const 0x180,
        LOONGARCH_CSR_DMW1 = const 0x181,
        LOONGARCH_CSR_DMW2 = const 0x182,
        CACHE_BASE = const CACHE_BASE,
        DMW_PABITS = const DMW_DA_BITS,
        LOONGARCH_CSR_CRMD = const 0x0,
        LOONGARCH_CSR_PRMD = const 0x1,
        LOONGARCH_CSR_EUEN = const 0x2,
        LONGSIZE = const core::mem::size_of::<usize>(),
        fw_arg0 = sym FW_ARG0,
        fw_arg1 = sym FW_ARG1,
        fw_arg2 = sym FW_ARG2,
        rust_main = sym rust_main,
    )
}

extern "C" fn rust_main(runtime_context: usize) -> ! {
    // 执行重定位，将所有地址从物理地址转换为虚拟地址
    super::relocate();
    super::Arch::init_boot_tls();
    println!("LoongArch64 Rust kernel entry.");

    let info = primary_info();
    let plan = if is_boot_from_uefi() {
        if super::efi::inherited_handoff() {
            // SAFETY: this boot CPU entered from the validated inherited trampoline.
            unsafe { super::efi::prepare_inherited_primary(info) };
            super::efi::restore_inherited_memory_map();
            crate::entry::plan_from_inventory(crate::source::BootSource::Inherited, None)
        } else {
            // SAFETY: the native EFI trampoline retained the live runtime context.
            unsafe { super::efi::finish_native(runtime_context) }
        }
    } else {
        setup_non_efi_fdt();
        crate::entry::prepare_primary(info, None);
        crate::entry::direct_plan()
    };
    let memory = crate::entry::execute_primary(plan);

    super::trap::per_cpu_trap_init(true);
    super::paging::relocate_kernel_to_vm_code(memory)
}

pub(super) fn primary_info() -> PrimaryCpuInitInfo {
    PrimaryCpuInitInfo {
        kernel_start: to_phys(sym_running_addr!(_head)).into(),
        kernel_end: to_phys(sym_running_addr!(__kernel_code_end)).into(),
        kernel_start_link: VM_LOAD_ADDRESS.into(),
    }
}

pub(crate) fn mmu_entry() -> ! {
    crate::prime_entry()
}

pub(super) fn is_boot_from_uefi() -> bool {
    // The LoongArch EFI wrapper passes one, null, and the system table.
    // U-Boot `go` may also pass `a0 == 1` as argc, so require the EFI-only
    // null second argument before treating `a2` as an EFI system table.
    unsafe { FW_ARG0 == 1 && FW_ARG1 == 0 && FW_ARG2 != 0 }
}

fn setup_non_efi_fdt() {
    let (arg0, arg1) = unsafe { (FW_ARG0, FW_ARG1) };

    if arg0 == UHI_FDT_ARG0 {
        try_set_fdt_from_addr(arg1);
    } else if is_uboot_go_call(arg0, arg1) {
        if !uboot_go_fdt_arg(arg0, arg1).is_some_and(try_set_fdt_from_addr) {
            println!("No FDT argument found in U-Boot go argv.");
        }
    } else {
        println!("No FDT setup from recognized non-UEFI boot ABI.");
    }
}

fn looks_like_uboot_go_argc(arg0: usize) -> bool {
    (1..=MAX_UBOOT_GO_ARGS).contains(&arg0)
}

fn is_uboot_go_call(argc: usize, argv: usize) -> bool {
    if !looks_like_uboot_go_argc(argc) || argv == 0 {
        return false;
    }

    let argv = crate::mem::phys_to_virt(to_phys(argv)).cast::<usize>();
    let entry_arg = unsafe { argv.read() };
    parse_uboot_go_addr_arg(entry_arg).is_some()
}

fn uboot_go_fdt_arg(argc: usize, argv: usize) -> Option<usize> {
    if argc < 2 || !is_uboot_go_call(argc, argv) {
        return None;
    }

    let argv = crate::mem::phys_to_virt(to_phys(argv)).cast::<usize>();
    for idx in 1..argc.min(MAX_UBOOT_GO_ARGS) {
        let arg = unsafe { argv.add(idx).read() };
        if let Some(addr) = parse_uboot_go_addr_arg(arg) {
            return Some(addr);
        }
    }
    None
}

fn parse_uboot_go_addr_arg(arg: usize) -> Option<usize> {
    if arg == 0 {
        return None;
    }

    let ptr = crate::mem::phys_to_virt(to_phys(arg)).cast_const();
    let mut idx = 0;
    if unsafe { ptr.read() } == b'0' && matches!(unsafe { ptr.add(1).read() }, b'x' | b'X') {
        idx = 2;
    }

    let mut value = 0usize;
    let mut has_digit = false;
    while idx < MAX_UBOOT_GO_ARG_LEN {
        let byte = unsafe { ptr.add(idx).read() };
        if byte == 0 {
            return has_digit.then_some(value);
        }

        let digit = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            b'A'..=b'F' => byte - b'A' + 10,
            _ => return None,
        } as usize;

        value = value.checked_mul(16)?.checked_add(digit)?;
        has_digit = true;
        idx += 1;
    }

    None
}

fn try_set_fdt_from_addr(addr: usize) -> bool {
    let paddr = to_phys(addr);
    if crate::fdt::set_fdt_addr_phys_if_valid(paddr) {
        println!("FDT setup from non-UEFI boot source: {addr:#x} -> {paddr:#x}");
        true
    } else {
        false
    }
}

#[unsafe(naked)]
pub(crate) unsafe extern "C" fn _secondary_entry(_arg: usize) -> ! {
    naked_asm!(
        "
        li.d        $t0, {dmw0_init}
        csrwr       $t0, {csr_dmw0}
        li.d        $t0, {dmw1_init}
        csrwr       $t0, {csr_dmw1}
        li.d        $t0, {dmw2_init}
        csrwr       $t0, {csr_dmw2}

        csrrd       $a0, {csr_cpuid}
        la.pcrel    $t0, {secondary_boot_args}
        li.d        $t1, {max_secondary_boot_args}
    1:
        ld.d        $t2, $t0, {boot_arg_hartid_offset}
        ld.d        $t3, $t0, {boot_arg_arg_offset}
        beq         $t2, $a0, 2f
        addi.d      $t0, $t0, {boot_arg_size}
        addi.d      $t1, $t1, -1
        bnez        $t1, 1b

        li.w        $t0,  0x1028
        iocsrrd.d   $t3,  $t0
        beqz        $t3, 3f
    2:
        move        $a0, $t3

        li.d        $t0, {page_offset}
        add.d       $t1, $a0, $t0
        ld.d        $sp, $t1, {stack_top_offset}
        add.d       $sp, $sp, $t0

        ibar        0
        dbar        0
        bl          {enable_mmu_secondary}
    3:
        idle        0
        b           3b
        ",
        dmw0_init = const CSR_DMW0_INIT,
        dmw1_init = const CSR_DMW1_INIT,
        dmw2_init = const CSR_DMW2_INIT,
        csr_dmw0 = const 0x180,
        csr_dmw1 = const 0x181,
        csr_dmw2 = const 0x182,
        csr_cpuid = const 0x20,
        secondary_boot_args = sym SECONDARY_BOOT_ARGS,
        max_secondary_boot_args = const MAX_SECONDARY_BOOT_ARGS,
        boot_arg_hartid_offset = const offset_of!(SecondaryBootArg, hartid),
        boot_arg_arg_offset = const offset_of!(SecondaryBootArg, arg),
        boot_arg_size = const core::mem::size_of::<SecondaryBootArg>(),
        page_offset = const PAGE_OFFSET,
        stack_top_offset = const offset_of!(PerCpuMeta, stack_top),
        enable_mmu_secondary = sym super::paging::enable_mmu_secondary,
    )
}
