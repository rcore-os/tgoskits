//! RV32 M-mode primary entry from a QEMU-style hart/FDT handoff.

use core::arch::naked_asm;

#[cfg(not(feature = "esp32p4-ram-early"))]
use crate::entry::PrimaryCpuInitInfo;

static mut BOOT_HARTID: usize = 0;
static mut EARLY_TRAP_CAUSE: usize = 0;
static mut EARLY_TRAP_PC: usize = 0;
static mut EARLY_TRAP_VALUE: usize = 0;

pub(super) fn boot_hartid() -> usize {
    // SAFETY: the boot hart writes this once before shared platform discovery.
    unsafe { BOOT_HARTID }
}

/// RV32 executable entry. Firmware passes hart ID in a0 and FDT in a1.
///
/// # Safety
/// The loader must place every load segment at its linked address and enter
/// in M-mode with a writable image-owned boot stack.
#[unsafe(naked)]
#[unsafe(no_mangle)]
#[unsafe(link_section = ".head.text")]
pub unsafe extern "C" fn _head(_hart_id: usize, _fdt: usize) -> ! {
    naked_asm!(
        ".option push", ".option norelax",
        "lla gp, __global_pointer$",
        "lla sp, __cpu0_stack_top",
        ".option pop",
        "andi sp, sp, -16",
        "csrci mstatus, 8",
        "csrw mie, zero",
        "la t0, {early_trap}",
        "csrw mtvec, t0",
        "mv tp, zero",
        "tail {primary_entry}",
        early_trap = sym early_trap,
        primary_entry = sym primary_entry,
    )
}

#[unsafe(naked)]
#[unsafe(link_section = ".text.early_trap")]
unsafe extern "C" fn early_trap() -> ! {
    naked_asm!(
        "csrr t0, mcause",
        "la t1, {cause}", "sw t0, 0(t1)",
        "csrr t0, mepc",
        "la t1, {pc}", "sw t0, 0(t1)",
        "csrr t0, mtval",
        "la t1, {value}", "sw t0, 0(t1)",
        "1: wfi", "j 1b",
        cause = sym EARLY_TRAP_CAUSE,
        pc = sym EARLY_TRAP_PC,
        value = sym EARLY_TRAP_VALUE,
    )
}

fn primary_entry(_hart_id: usize, _fdt: usize) -> ! {
    clear_bss();
    #[cfg(feature = "esp32p4-ram-early")]
    p4_entry();

    #[cfg(not(feature = "esp32p4-ram-early"))]
    {
        // SAFETY: this is the only hart admitted into the single-hart profile.
        unsafe {
            BOOT_HARTID = _hart_id;
            crate::fdt::FDT_ADDR = _fdt;
        }

        crate::entry::prepare_primary(
            PrimaryCpuInitInfo {
                kernel_start: (_head as *const () as usize).into(),
                kernel_end: (__kernel_code_end as *const () as usize).into(),
                kernel_start_link: crate::consts::VM_LOAD_ADDRESS.into(),
            },
            None,
        );
        crate::entry::finish_primary();
        // SAFETY: no address-space transition occurs in the RV32 M-mode profile;
        // the selected UART retains its identity-mapped register window.
        unsafe { crate::console::begin_relocation(Ok(())) };
        crate::prime_entry()
    }
}

#[cfg(feature = "esp32p4-ram-early")]
fn p4_entry() -> ! {
    #[cfg(feature = "esp32p4-runtime-init")]
    {
        // P4 RAM boots without firmware tables. The download-mode image does
        // not use the flash second-stage bootloader, so its reserved range is
        // left untouched and the remaining HP SRAM is exposed in two regions.
        const P4_RAM_START: usize = 0x4ff4_0000;
        const P4_APP_RAM_END: usize = 0x4ffa_dfc0;
        const P4_PSRAM_END: usize = 0x4a00_0000;

        crate::entry::prepare_primary(
            crate::entry::PrimaryCpuInitInfo {
                kernel_start: (_head as *const () as usize).into(),
                kernel_end: (__kernel_code_end as *const () as usize).into(),
                kernel_start_link: crate::consts::VM_LOAD_ADDRESS.into(),
            },
            None,
        );
        crate::mem::add_memory_descriptor(crate::mem::MemoryDescriptor::new_with_range(
            P4_RAM_START..P4_APP_RAM_END,
            crate::mem::MemoryType::Free,
        ))
        .expect("P4 application SRAM range must be reservable");
        crate::entry::finish_primary();
        crate::mem::add_memory_descriptor(crate::mem::MemoryDescriptor::new_with_range(
            (__kernel_code_end as *const () as usize)..P4_PSRAM_END,
            crate::mem::MemoryType::Free,
        ))
        .expect("P4 upper SRAM range must be reservable");
        // SAFETY: no address-space transition occurs, and the boot console is
        // still owned by the primary CPU.
        unsafe { crate::console::begin_relocation(Ok(())) };
        crate::prime_entry()
    }

    #[cfg(not(feature = "esp32p4-runtime-init"))]
    #[cfg(not(feature = "esp32p4-ram-loader"))]
    #[cfg(not(feature = "esp32p4-ram-trampoline"))]
    #[cfg(not(feature = "esp32p4-timer-test"))]
    #[cfg(not(feature = "esp32p4-psram-test"))]
    #[cfg(not(feature = "esp32p4-psram-loader"))]
    #[cfg(feature = "esp32p4-runtime-entry")]
    {
        unsafe extern "C" {
            fn __arceos_esp32p4_entry() -> !;
        }
        // SAFETY: the P4 image supplies this entry and runs on its boot stack.
        unsafe { __arceos_esp32p4_entry() }
    }
    #[cfg(feature = "esp32p4-ram-loader")]
    {
        unsafe extern "C" {
            fn __arceos_esp32p4_loader() -> !;
        }
        // SAFETY: the loader image supplies this entry and runs on the
        // someboot boot stack after clearing BSS.
        unsafe { __arceos_esp32p4_loader() }
    }
    #[cfg(feature = "esp32p4-ram-trampoline")]
    {
        unsafe extern "C" {
            fn __arceos_esp32p4_trampoline() -> !;
        }
        // SAFETY: the trampoline image supplies this entry and runs on the
        // someboot boot stack after clearing BSS.
        unsafe { __arceos_esp32p4_trampoline() }
    }
    #[cfg(feature = "esp32p4-timer-test")]
    {
        unsafe extern "C" {
            fn __arceos_esp32p4_timer_test() -> !;
        }
        // SAFETY: the timer test image supplies this entry and runs on the
        // someboot boot stack after clearing BSS.
        unsafe { __arceos_esp32p4_timer_test() }
    }
    #[cfg(feature = "esp32p4-psram-test")]
    {
        unsafe extern "C" {
            fn __arceos_esp32p4_psram_test() -> !;
        }
        // SAFETY: the PSRAM test image supplies this entry and runs on the
        // someboot boot stack after clearing BSS.
        unsafe { __arceos_esp32p4_psram_test() }
    }
    #[cfg(feature = "esp32p4-psram-loader")]
    {
        unsafe extern "C" {
            fn __arceos_esp32p4_loader() -> !;
        }
        // SAFETY: the PSRAM loader image supplies this entry and runs on its
        // boot stack after clearing BSS.
        unsafe { __arceos_esp32p4_loader() }
    }
    #[cfg(feature = "esp32p4-flash-loader")]
    {
        unsafe extern "C" {
            fn __arceos_esp32p4_flash_loader() -> !;
        }
        // SAFETY: the Flash loader image supplies this entry and runs on its
        // boot stack after clearing BSS.
        unsafe { __arceos_esp32p4_flash_loader() }
    }
    #[cfg(not(any(
        feature = "esp32p4-runtime-init",
        feature = "esp32p4-ram-loader",
        feature = "esp32p4-ram-trampoline",
        feature = "esp32p4-timer-test",
        feature = "esp32p4-psram-test",
        feature = "esp32p4-psram-loader",
        feature = "esp32p4-flash-loader",
        feature = "esp32p4-runtime-entry"
    )))]
    unsafe {
        let delay: unsafe extern "C" fn(u32) = core::mem::transmute(0x4fc0_003cusize);
        let printf: unsafe extern "C" fn(*const u8, ...) -> i32 =
            core::mem::transmute(0x4fc0_0024usize);
        loop {
            delay(1_000_000);
            printf(c"ARCEOS_ESP32P4_SOMEBOOT_EARLY\r\n".as_ptr().cast());
        }
    }
}

fn clear_bss() {
    let start = __bss_start as *const () as usize;
    let stop = __bss_stop as *const () as usize;
    let stack_start = __cpu0_stack as *const () as usize;
    let stack_stop = __cpu0_stack_top as *const () as usize;
    if start < stack_start {
        // SAFETY: only .bss before the live boot stack is written.
        unsafe { core::ptr::write_bytes(start as *mut u8, 0, stack_start - start) };
    }
    if stack_stop < stop {
        // SAFETY: only .bss after the live boot stack is written.
        unsafe { core::ptr::write_bytes(stack_stop as *mut u8, 0, stop - stack_stop) };
    }
}

unsafe extern "C" {
    fn __kernel_code_end();
    fn __bss_start();
    fn __bss_stop();
    fn __cpu0_stack();
    fn __cpu0_stack_top();
}
