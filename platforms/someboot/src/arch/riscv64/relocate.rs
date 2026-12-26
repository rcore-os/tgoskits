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

/// Applies relocations from the prechecked handoff record.
///
/// This runs at the physical entry before any GOT or global value is usable.
/// It reads only its arguments and the validated record range.
///
/// # Safety
/// `window_paddr` must be the readable, aligned, immutable two-page handoff
/// window and the caller must run at the physical entry with translation off.
pub unsafe extern "C" fn apply_hot(window_paddr: usize) -> usize {
    let rela_start = unsafe { precheck_hot_relocations(window_paddr) };
    if rela_start == 0 {
        return 1;
    }
    let rela_len = unsafe { core::ptr::read_unaligned((window_paddr + 56) as *const u64) };
    if rela_len == 0 {
        return 0;
    }
    let image_start = unsafe { core::ptr::read_unaligned((window_paddr + 24) as *const u64) };
    // The handoff and the live image must agree on the only RELA table.
    // Use the same PC-relative writable bounds and validation as cold boot.
    if image_start as usize != sym_addr!(_head)
        || rela_start as usize != ext_sym_addr!(__rela_dyn_begin)
        || (rela_start + rela_len) as usize != ext_sym_addr!(__rela_dyn_end)
    {
        return 1;
    }
    usize::from(!try_apply())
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
