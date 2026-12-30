//! Execution-privilege selection for the RISC-V backend.
//!
//! Shared trap, boot, interrupt and translation code reaches control state
//! only through this module. XLEN is an independent axis: each privilege
//! implementation consumes the width-specific layouts and assembly macros
//! instead of selecting a target architecture.
//!
//! The final image's explicit `riscv_privilege` reaches the crate as
//! `ax_riscv_privilege`; that cfg is the only static privilege selector.

#[cfg(ax_riscv_privilege = "m")]
compile_error!(
    "the RISC-V M-mode CPU backend is not implemented in this change (#3613); only supervisor \
     kernel images can be built"
);

#[cfg(not(ax_riscv_privilege = "m"))]
macro_rules! __privilege_asm_macros {
    () => {
        r#"
        .ifndef PRIV_ASM_MACROS_FLAG
        .equ PRIV_ASM_MACROS_FLAG, 1

        .macro PRIV_SWAP_SCRATCH reg
            csrrw \reg, sscratch, \reg
        .endm
        .macro PRIV_CSRR_SCRATCH rd
            csrr \rd, sscratch
        .endm
        .macro PRIV_CSRW_SCRATCH rs
            csrw sscratch, \rs
        .endm
        .macro PRIV_CSRR_STATUS rd
            csrr \rd, sstatus
        .endm
        .macro PRIV_CSRW_STATUS rs
            csrw sstatus, \rs
        .endm
        .macro PRIV_CSRR_EPC rd
            csrr \rd, sepc
        .endm
        .macro PRIV_CSRW_EPC rs
            csrw sepc, \rs
        .endm
        .macro PRIV_CSRR_CAUSE rd
            csrr \rd, scause
        .endm
        .macro PRIV_CSRR_TVAL rd
            csrr \rd, stval
        .endm
        .macro PRIV_BRANCH_IF_USER status, tmp, label
            andi \tmp, \status, 1 << 8
            beqz \tmp, \label
        .endm
        .macro PRIV_BRANCH_IF_KERNEL status, tmp, label
            andi \tmp, \status, 1 << 8
            bnez \tmp, \label
        .endm
        .macro PRIV_RETURN_FROM_TRAP
            sret
        .endm

        .endif"#
    };
}

#[cfg(not(ax_riscv_privilege = "m"))]
pub(crate) mod supervisor;

#[cfg(not(ax_riscv_privilege = "m"))]
pub(crate) use supervisor::*;
