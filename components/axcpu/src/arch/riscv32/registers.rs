//! RV32 integer register image in architectural register order.

/// Saved x0 through x31. x0 is always zero; x2 contains the interrupted SP.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct GeneralRegisters {
    /// Integer register values indexed by architectural register number.
    pub x: [usize; 32],
}

impl GeneralRegisters {
    /// Reads one architectural integer register.
    pub const fn get(&self, index: usize) -> usize {
        self.x[index]
    }

    /// Writes one architectural integer register except hardwired x0.
    pub fn set(&mut self, index: usize, value: usize) {
        if index != 0 {
            self.x[index] = value;
        }
    }
}

const _: () =
    assert!(core::mem::size_of::<GeneralRegisters>() == 32 * core::mem::size_of::<usize>());

/// Reads the task-owned thread pointer register.
pub fn read_tp() -> usize {
    let value: usize;
    // SAFETY: reading TP has no side effects.
    unsafe { core::arch::asm!("mv {}, tp", out(reg) value, options(nomem, nostack)) }
    value
}

/// Writes the task-owned thread pointer register.
///
/// # Safety
/// The caller owns current task publication on this hart.
pub unsafe fn write_tp(value: usize) {
    // SAFETY: the caller owns the current task publication boundary.
    unsafe { core::arch::asm!("mv tp, {}", in(reg) value, options(nostack)) }
}

/// Reads M-mode scratch, reserved for the CPU area only in kernel-TLS mode.
pub fn read_mscratch() -> usize {
    let value: usize;
    // SAFETY: reading the current hart's machine scratch CSR is side-effect free.
    unsafe { core::arch::asm!("csrr {}, mscratch", out(reg) value, options(nomem, nostack)) }
    value
}

/// Writes M-mode scratch at the offline CPU installation boundary.
///
/// # Safety
/// The caller must own the offline hart and retain the pointed-to area.
pub unsafe fn write_mscratch(value: usize) {
    // SAFETY: the caller owns this hart's scratch register.
    unsafe { core::arch::asm!("csrw mscratch, {}", in(reg) value, options(nostack)) }
}
