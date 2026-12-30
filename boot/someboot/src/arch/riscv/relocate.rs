use super::entry::_head;
use crate::consts::VM_LOAD_ADDRESS;
#[cfg(target_arch = "riscv64")]
use crate::elf::hot;

const R_RISCV_RELATIVE: u32 = 3;

pub fn apply() {
    assert!(try_apply(), "invalid kernel relocation table");
}

pub(crate) fn try_apply() -> bool {
    let load_offset = get_load_offset();
    // SAFETY: PC-relative linker addresses describe this live image, whose
    // data and RELRO storage is writable before the final page tables exist.
    unsafe {
        if !crate::elf::apply_reloc(
            load_offset,
            ext_sym_addr!(__rela_dyn_begin) as _,
            ext_sym_addr!(__rela_dyn_end) as _,
            R_RISCV_RELATIVE,
            ext_sym_addr!(_srodata)..ext_sym_addr!(__cpu0_stack),
        ) {
            return false;
        }
        ax_cpu::cache::flush_icache_all();
    }
    true
}

/// Returns zero on success or a diagnostic code for the physical stop loop.
///
/// # Safety
/// `window_paddr` must be the readable, aligned, immutable two-page handoff
/// window and the caller must run at the physical entry with translation off.
#[cfg(target_arch = "riscv64")]
pub unsafe extern "C" fn apply_hot(window_paddr: usize) -> usize {
    let image = sym_addr!(_head);
    let rela = ext_sym_addr!(__rela_dyn_begin)..ext_sym_addr!(__rela_dyn_end);
    // SAFETY: the physical entry owns the image and immutable window. The
    // linker addresses here and in try_apply are all PC-relative.
    unsafe { hot::apply(window_paddr, image, rela) }
}

pub fn reset() {
    unsafe {
        crate::elf::reset(
            ext_sym_addr!(__rela_dyn_begin) as _,
            ext_sym_addr!(__rela_dyn_end) as _,
            R_RISCV_RELATIVE,
        );
        ax_cpu::cache::flush_icache_all();
    }
}

/// Restores linked addresses after switching to the high mapping.
#[cfg(target_arch = "riscv64")]
pub fn reset_hot() {
    // SAFETY: only the boot hart is running, the final mapping is live, and
    // the physical pass validated the same RISC-V relative relocations.
    unsafe { hot::reset(R_RISCV_RELATIVE, ax_cpu::cache::flush_icache_all) };
}

fn get_load_offset() -> i128 {
    sym_addr!(_head) as i128 - VM_LOAD_ADDRESS as i128
}
