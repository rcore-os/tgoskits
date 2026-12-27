//! Standard V state for the RV64 user-entry boundary, with VLEN = 128.

use core::mem::offset_of;

use riscv::register::sstatus::{self, Sstatus, VS};

use super::super::capability::vector_register_bytes;

const REGISTER_BYTES: usize = 16;

// All fields are words, including in untrusted signal-frame copies. Never
// store a pointer in the user context or use a user-provided transfer size.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub(super) struct UserVector {
    registers: [[usize; REGISTER_BYTES / size_of::<usize>()]; 32],
    csrs: Controls,
}

#[derive(Clone, Copy, Debug)]
#[repr(C)]
struct Controls {
    vstart: usize,
    vl: usize,
    vtype: usize,
    vcsr: usize,
}

// The entry macros use a temporary descriptor whose storage is kernel-owned.
#[repr(C)]
struct Bank {
    registers: *mut usize,
    csrs: Controls,
}

macro_rules! transfer {
    ($op:literal, $bank:expr) => {
        core::arch::asm!(
            include_str!("../entry/vector.S"),
            $op,
            ".purgem PUSH_VECTOR_REGS",
            ".purgem POP_VECTOR_REGS",
            vector_registers = const offset_of!(Bank, registers),
            vector_vstart = const offset_of!(Bank, csrs) + offset_of!(Controls, vstart),
            vector_vl = const offset_of!(Bank, csrs) + offset_of!(Controls, vl),
            vector_vtype = const offset_of!(Bank, csrs) + offset_of!(Controls, vtype),
            vector_vcsr = const offset_of!(Bank, csrs) + offset_of!(Controls, vcsr),
            in("t0") $bank,
            out("t1") _, out("t2") _, out("t4") _,
            options(nostack),
        )
    };
}

impl UserVector {
    pub(super) const RESET: Self = Self {
        registers: [[0; REGISTER_BYTES / size_of::<usize>()]; 32],
        csrs: Controls {
            vstart: 0,
            vl: 0,
            vtype: 1 << (usize::BITS - 1),
            vcsr: 0,
        },
    };

    fn bank(&mut self) -> Bank {
        Bank {
            registers: self.registers.as_mut_ptr().cast(),
            csrs: self.csrs,
        }
    }

    /// # Safety
    /// Called on a pinned hart with interrupts disabled, immediately before
    /// entering user mode. The kernel must not keep live vector registers.
    pub(super) unsafe fn restore(&mut self, status: &mut Sstatus) -> bool {
        if vector_register_bytes() != Some(REGISTER_BYTES) {
            status.set_vs(VS::Off);
            return false;
        }
        let bank = self.bank();
        // SAFETY: The checked width bounds every whole-register load within
        // the live, aligned register array. The macro resets vstart before
        // loading and restores user CSRs only after the last memory access.
        unsafe {
            sstatus::set_vs(VS::Dirty);
            transfer!("POP_VECTOR_REGS", &bank);
        }
        status.set_vs(VS::Clean);
        true
    }

    /// # Safety
    /// Must follow a successful restore on the same hart before any interrupt
    /// dispatch or scheduling. User traps preserve the enabled VS field.
    pub(super) unsafe fn save(&mut self) {
        let mut bank = self.bank();
        // SAFETY: The hart still has the checked VLEN. Only this invocation
        // owns the 32 registers of writable storage and the CSR descriptor.
        unsafe {
            transfer!("PUSH_VECTOR_REGS", &mut bank);
            sstatus::set_vs(VS::Off);
        }
        self.csrs = bank.csrs;
    }
}
