use super::entry::_head;
use crate::{consts::VM_LOAD_ADDRESS, kexec::precheck_hot_relocations};

const R_RISCV_RELATIVE: u32 = 3;

pub fn apply() {
    assert!(try_apply(), "invalid kernel relocation table");
}

pub(super) fn try_apply() -> bool {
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
pub unsafe extern "C" fn apply_hot(window_paddr: usize) -> usize {
    let image = sym_addr!(_head);
    let begin = ext_sym_addr!(__rela_dyn_begin);
    let end = ext_sym_addr!(__rela_dyn_end);
    // SAFETY: the entry contract keeps the window readable and immutable;
    // all three live addresses come from PC-relative instructions, not the GOT.
    if let Err(error) = unsafe { precheck_hot_relocations(window_paddr, image, begin..end) } {
        return error as usize;
    }
    usize::from(begin != end && !try_apply())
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

/// Undoes the hot relocations using the validated record range converted to
/// the high virtual mapping. The cold path keeps using linker symbols.
pub fn reset_hot() {
    if let Some(record) = crate::kexec::record() {
        let Some(start) = usize::try_from(record.rela.start).ok() else {
            reset();
            return;
        };
        let Some(len) = usize::try_from(record.rela.len).ok() else {
            reset();
            return;
        };
        if len == 0 {
            return;
        }
        let start = crate::mem::phys_to_virt(start) as usize;
        let Some(end) = start.checked_add(len) else {
            reset();
            return;
        };
        unsafe {
            crate::elf::reset(start as *mut u8, end as *const u8, R_RISCV_RELATIVE);
        }
        ax_cpu::cache::flush_icache_all();
        return;
    }
    reset();
}

fn get_load_offset() -> i128 {
    sym_addr!(_head) as i128 - VM_LOAD_ADDRESS as i128
}
