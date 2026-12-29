use ax_cpu::cache::flush_icache_all;

use crate::{arch::head::_head, consts::VM_LOAD_ADDRESS, kexec::precheck_hot_relocations};

// AArch64 重定位类型常量
const R_AARCH64_RELATIVE: u32 = 1027;

/// 计算加载偏移量 (实际地址 - 链接地址)
fn get_load_offset() -> i128 {
    sym_addr!(_head) as i128 - VM_LOAD_ADDRESS as i128
}

/// 应用 .rela.dyn 重定位
pub fn apply() {
    assert!(try_apply(), "invalid kernel relocation table");
}

pub(crate) extern "C" fn try_apply() -> bool {
    // SAFETY: the PC-relative linker bounds describe this live, uniquely
    // owned image. Data and RELRO are writable during early relocation.
    unsafe {
        crate::elf::apply_reloc(
            get_load_offset(),
            ext_sym_addr!(__rela_dyn_begin) as _,
            ext_sym_addr!(__rela_dyn_end) as _,
            R_AARCH64_RELATIVE,
            ext_sym_addr!(_srodata)..ext_sym_addr!(__cpu0_stack),
        )
    }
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
            R_AARCH64_RELATIVE,
        );
        flush_icache_all();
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
            crate::elf::reset(start as *mut u8, end as *const u8, R_AARCH64_RELATIVE);
        }
        flush_icache_all();
        return;
    }
    reset();
}

// pub(crate) fn print_reloc_info() {
//     unsafe {
//         let rela_start = ext_sym_addr!(__rela_dyn_begin);
//         let rela_end = ext_sym_addr!(__rela_dyn_end);
//         let rela_size = rela_end - rela_start;
//         let rela_count = rela_size / core::mem::size_of::<crate::elf::Rela>();
//         println!(
//             "Relocation entries from {:#x} to {:#x}, count: {}",
//             rela_start, rela_end, rela_count
//         );

//         let rela_slice =
//             core::slice::from_raw_parts(rela_start as *const crate::elf::Rela, rela_count);

//         for (i, rela) in rela_slice.iter().enumerate() {
//             println!(
//                 "Reloc[{}]: offset={:#x}, val={:#x}, addend={:#x}",
//                 i,
//                 rela.r_offset,
//                 (rela.r_offset as usize as *const u64).read(),
//                 rela.r_addend
//             );
//         }
//     }
// }
