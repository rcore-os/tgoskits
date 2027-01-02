//! Position-independent transition from an identity mapping to the hot entry.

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
        let start = jump as *const () as usize;
        let len = (__someboot_trampoline_end as *const () as usize)
            .checked_sub(start)
            .filter(|&len| len != 0 && len <= page.len())
            .ok_or(KexecError::InvalidSize)?;
        // SAFETY: the immutable naked function and its end symbol delimit one
        // contiguous instruction sequence. The destination is exclusively borrowed.
        let code = unsafe { core::slice::from_raw_parts(start as *const u8, len) };
        page[..len].copy_from_slice(code);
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

unsafe extern "C" {
    fn __someboot_trampoline_end();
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
