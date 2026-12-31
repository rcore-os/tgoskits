//! Position-independent transitions from an identity mapping to a kexec target.

use super::KexecError;

/// Physical branch target and boot CPU state captured before device shutdown.
/// The caller owns the page containing the copied instructions.
pub struct Trampoline {
    address: usize,
    #[cfg(target_arch = "riscv64")]
    hart: usize,
}

impl Trampoline {
    /// Copies the native trampoline into the outgoing kernel's private page.
    /// `address` is the page's physical base. Only a single boot CPU is supported.
    pub fn prepare(page: &mut [u8], address: usize) -> Result<Self, KexecError> {
        copy_stub(
            page,
            jump as *const () as usize,
            __someboot_trampoline_end as *const () as usize,
        )?;
        Ok(Self {
            address,
            #[cfg(target_arch = "riscv64")]
            hart: crate::smp::cpu_idx_to_id(0).ok_or(KexecError::InvalidField)?,
        })
    }

    /// Disables translation in place and branches to the physical hot entry.
    ///
    /// # Safety
    /// On the sole boot CPU with interrupts, preemption and device DMA stopped,
    /// the copied page must still be intact and executable at its identity address.
    /// The caller must publish the instructions and data to the CPU, retain the
    /// complete target and record, and supply their validated physical entry and
    /// window addresses. The trusted receiver must follow the Someboot hot ABI.
    pub unsafe fn enter(&self, entry: u64, window: u64) -> ! {
        cfg_select! {
            target_arch = "aarch64" => {
                // SAFETY: the identity mapping contains exactly the copied `jump`.
                let branch: unsafe extern "C" fn(usize, usize) -> ! =
                    unsafe { core::mem::transmute(self.address) };
                // SAFETY: the caller has published the target and handoff window.
                unsafe { branch(entry as usize, window as usize) }
            }
            target_arch = "riscv64" => {
                // SAFETY: the identity mapping contains exactly the copied `jump`.
                let branch: unsafe extern "C" fn(usize, usize, usize) -> ! =
                    unsafe { core::mem::transmute(self.address) };
                // SAFETY: the caller retains both payloads on the same boot hart.
                unsafe { branch(entry as usize, window as usize, self.hart) }
            }
        }
    }
}

/// Physical segment-relocating trampoline for Linux `kexec_load(2)`.
///
/// The caller owns the page containing the copied instructions and must keep it
/// strictly disjoint from all destination segments.
pub struct RelocateTrampoline {
    address: usize,
    #[cfg(target_arch = "riscv64")]
    hart: usize,
}

impl RelocateTrampoline {
    /// Copies the native segment-relocating trampoline into a caller-owned page.
    /// `address` is the page's physical base.
    pub fn prepare(page: &mut [u8], address: usize) -> Result<Self, KexecError> {
        copy_stub(
            page,
            relocate_jump as *const () as usize,
            __someboot_relocate_trampoline_end as *const () as usize,
        )?;
        Ok(Self {
            address,
            #[cfg(target_arch = "riscv64")]
            hart: crate::smp::cpu_idx_to_id(0).ok_or(KexecError::InvalidField)?,
        })
    }

    /// Disables translation, copies all pages described by `indirection_head`,
    /// synchronizes caches, and branches to `entry`.
    ///
    /// # Safety
    /// On the sole boot CPU with interrupts, preemption, and device DMA stopped:
    /// - The copied trampoline page must remain intact and executable at its
    ///   identity address and must not overlap any copy destination.
    /// - Every source page and indirection descriptor page reachable from
    ///   `indirection_head` (when non-zero) must be cleaned to the point of
    ///   coherency, page-aligned, valid physical RAM, and strictly disjoint
    ///   from all copy destinations.
    /// - Every destination range in the list must be valid writable physical
    ///   RAM, terminated by [`IND_DONE`].
    pub unsafe fn enter(&self, indirection_head: u64, entry: u64, fdt_addr: u64) -> ! {
        cfg_select! {
            target_arch = "aarch64" => {
                // SAFETY: the identity mapping contains exactly the copied `relocate_jump`.
                let branch: unsafe extern "C" fn(usize, usize, usize) -> ! =
                    unsafe { core::mem::transmute(self.address) };
                // SAFETY: the caller has published the trampoline, descriptor list, and source pages.
                unsafe { branch(indirection_head as usize, entry as usize, fdt_addr as usize) }
            }
            target_arch = "riscv64" => {
                // SAFETY: the identity mapping contains exactly the copied `relocate_jump`.
                let branch: unsafe extern "C" fn(usize, usize, usize, usize) -> ! =
                    unsafe { core::mem::transmute(self.address) };
                // SAFETY: the caller has published the trampoline, descriptor list, and source pages.
                unsafe {
                    branch(
                        indirection_head as usize,
                        entry as usize,
                        fdt_addr as usize,
                        self.hart,
                    )
                }
            }
        }
    }
}

fn copy_stub(page: &mut [u8], start: usize, end: usize) -> Result<(), KexecError> {
    let len = end
        .checked_sub(start)
        .filter(|&len| len != 0 && len <= page.len())
        .ok_or(KexecError::InvalidSize)?;
    // SAFETY: the immutable naked function and its end symbol delimit one
    // contiguous instruction sequence. The destination is exclusively borrowed.
    let code = unsafe { core::slice::from_raw_parts(start as *const u8, len) };
    page[..len].copy_from_slice(code);
    Ok(())
}

unsafe extern "C" {
    fn __someboot_trampoline_end();
    fn __someboot_relocate_trampoline_end();
}

#[cfg(target_arch = "riscv64")]
#[unsafe(naked)]
unsafe extern "C" fn jump(_entry: usize, _window: usize, _hart: usize) -> ! {
    core::arch::naked_asm!(
        "csrci sstatus, 2",
        "csrw sie, zero",
        "mv t0, a0",
        "mv a0, a2",
        "csrw satp, zero",
        "sfence.vma zero, zero",
        "jr t0",
        ".global __someboot_trampoline_end",
        "__someboot_trampoline_end:",
    )
}

#[cfg(target_arch = "riscv64")]
#[unsafe(naked)]
unsafe extern "C" fn relocate_jump(_head: usize, _entry: usize, _fdt: usize, _hart: usize) -> ! {
    core::arch::naked_asm!(
        "csrci sstatus, 2",
        "csrw sie, zero",
        "csrw sip, zero",
        "mv s0, a0",
        "mv s1, a1",
        "mv s2, a2",
        "mv s3, a3",
        "mv s4, zero",
        "csrw satp, zero",
        "sfence.vma zero, zero",
        "beqz s0, 4f",
        "1:",
        "ld t0, 0(s0)",
        "addi s0, s0, 8",
        "andi t1, t0, 0x1",
        "beqz t1, 2f",
        "andi s4, t0, -16",
        "j 1b",
        "2:",
        "andi t1, t0, 0x2",
        "beqz t1, 3f",
        "andi s0, t0, -16",
        "j 1b",
        "3:",
        "andi t1, t0, 0x4",
        "bnez t1, 4f",
        "andi t1, t0, 0x8",
        "beqz t1, 1b",
        "andi t0, t0, -16",
        "li t3, 512",
        "5:",
        "ld t1, 0(t0)",
        "sd t1, 0(s4)",
        "addi t0, t0, 8",
        "addi s4, s4, 8",
        "addi t3, t3, -1",
        "bnez t3, 5b",
        "j 1b",
        "4:",
        "mv a0, s3",
        "mv a1, s2",
        "mv a2, s1",
        "mv a3, zero",
        "mv a4, zero",
        "mv a5, zero",
        "mv a6, zero",
        "mv a7, zero",
        "mv s0, zero",
        "mv s1, zero",
        "mv s2, zero",
        "mv s3, zero",
        "mv s4, zero",
        "mv s5, zero",
        "mv s6, zero",
        "mv s7, zero",
        "mv s8, zero",
        "mv s9, zero",
        "mv s10, zero",
        "mv s11, zero",
        "mv t0, zero",
        "mv t1, zero",
        "mv t2, zero",
        "mv t3, zero",
        "mv t4, zero",
        "mv t5, zero",
        "mv t6, zero",
        "csrw sepc, zero",
        "csrw scause, zero",
        "csrw sscratch, zero",
        "fence.i",
        "jr a2",
        ".global __someboot_relocate_trampoline_end",
        "__someboot_relocate_trampoline_end:",
    )
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn jump(_entry: usize, _window: usize) -> ! {
    core::arch::naked_asm!(
        "msr daifset, #0xf",
        "mov x9, x0",
        "mov x0, x1",
        "mrs x10, sctlr_el1",
        "bic x10, x10, #(1 << 0)",
        "bic x10, x10, #(1 << 2)",
        "bic x10, x10, #(1 << 12)",
        "msr sctlr_el1, x10",
        "isb",
        "ic iallu",
        "dsb sy",
        "br x9",
        ".global __someboot_trampoline_end",
        "__someboot_trampoline_end:",
    )
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn relocate_jump(_head: usize, _entry: usize, _fdt: usize) -> ! {
    core::arch::naked_asm!(
        "msr daifset, #0xf",
        "msr spsel, #1",
        "mov x19, x0",
        "mov x20, x1",
        "mov x21, x2",
        "mov x22, xzr",
        "mrs x9, sctlr_el1",
        "bic x9, x9, #(1 << 0)",
        "bic x9, x9, #(1 << 2)",
        "bic x9, x9, #(1 << 12)",
        "msr sctlr_el1, x9",
        "isb",
        "ic iallu",
        "dsb sy",
        "mrs x9, ctr_el0",
        "ubfx x9, x9, #16, #4",
        "mov x23, #4",
        "lsl x23, x23, x9",
        "cbz x19, 4f",
        "1:",
        "ldr x10, [x19], #8",
        "tbz x10, #0, 2f",
        "bic x22, x10, #0xfff",
        "b 1b",
        "2:",
        "tbz x10, #1, 3f",
        "bic x19, x10, #0xfff",
        "b 1b",
        "3:",
        "tbnz x10, #2, 4f",
        "tbz x10, #3, 1b",
        "bic x11, x10, #0xfff",
        "mov x12, x22",
        "add x13, x22, #4096",
        "5:",
        "dc civac, x12",
        "add x12, x12, x23",
        "cmp x12, x13",
        "b.lo 5b",
        "dsb sy",
        "mov x14, #256",
        "6:",
        "ldp x15, x16, [x11], #16",
        "stp x15, x16, [x22], #16",
        "subs x14, x14, #1",
        "b.ne 6b",
        "b 1b",
        "4:",
        "dsb sy",
        "ic iallu",
        "dsb sy",
        "isb",
        "mov x0, x21",
        "mov x1, xzr",
        "mov x2, xzr",
        "mov x3, xzr",
        "br x20",
        ".global __someboot_relocate_trampoline_end",
        "__someboot_relocate_trampoline_end:",
    )
}
