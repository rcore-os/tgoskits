/// Privilege-owned assembly control mappings.
///
/// The shared trap and boot assembly uses these names; the selected privilege
/// implementation supplies the definitions for its CSRs and trap-return form.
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

#[cfg(target_pointer_width = "32")]
macro_rules! __asm_macros {
    () => {
        r#"
        .ifndef XLENB
        .equ XLENB, 4

        .macro LDR rd, rs, off
            lw \rd, \off*XLENB(\rs)
        .endm
        .macro STR rs2, rs1, off
            sw \rs2, \off*XLENB(\rs1)
        .endm
        .macro LW rd, mem
            lw \rd, \mem
        .endm
        .macro SW rs, mem
            sw \rs, \mem
        .endm
        // RV32 trap frames carry two tail words for 16-byte alignment.
        .macro ZERO_TRAPFRAME_TAIL
            STR zero, sp, 34
            STR zero, sp, 35
        .endm

        .macro _asm_extable, from, to
            .pushsection __ex_table, "a"
            .balign 4
            .word   \from - _ex_table_start
            .word   \to - _ex_table_start
            .popsection
        .endm

        .endif"#
    };
}

#[cfg(feature = "fp-simd")]
#[cfg(target_pointer_width = "32")]
macro_rules! include_fp_asm_macros {
    () => {
        concat!(
            __asm_macros!(),
            __privilege_asm_macros!(),
            r#"
            .ifndef FP_MACROS_FLAG
            .equ FP_MACROS_FLAG, 1

            .attribute arch, "rv32imafc"

            .macro PUSH_POP_FLOAT_REGS, op, base
                \op f0, 0 * 4(\base)
                \op f1, 1 * 4(\base)
                \op f2, 2 * 4(\base)
                \op f3, 3 * 4(\base)
                \op f4, 4 * 4(\base)
                \op f5, 5 * 4(\base)
                \op f6, 6 * 4(\base)
                \op f7, 7 * 4(\base)
                \op f8, 8 * 4(\base)
                \op f9, 9 * 4(\base)
                \op f10, 10 * 4(\base)
                \op f11, 11 * 4(\base)
                \op f12, 12 * 4(\base)
                \op f13, 13 * 4(\base)
                \op f14, 14 * 4(\base)
                \op f15, 15 * 4(\base)
                \op f16, 16 * 4(\base)
                \op f17, 17 * 4(\base)
                \op f18, 18 * 4(\base)
                \op f19, 19 * 4(\base)
                \op f20, 20 * 4(\base)
                \op f21, 21 * 4(\base)
                \op f22, 22 * 4(\base)
                \op f23, 23 * 4(\base)
                \op f24, 24 * 4(\base)
                \op f25, 25 * 4(\base)
                \op f26, 26 * 4(\base)
                \op f27, 27 * 4(\base)
                \op f28, 28 * 4(\base)
                \op f29, 29 * 4(\base)
                \op f30, 30 * 4(\base)
                \op f31, 31 * 4(\base)
            .endm

            .macro PUSH_FLOAT_REGS, base
                PUSH_POP_FLOAT_REGS fsw, \base
            .endm

            .macro POP_FLOAT_REGS, base
                PUSH_POP_FLOAT_REGS flw, \base
            .endm

            .macro CLEAR_FLOAT_REGS
                fmv.w.x f0, x0
                fmv.w.x f1, x0
                fmv.w.x f2, x0
                fmv.w.x f3, x0
                fmv.w.x f4, x0
                fmv.w.x f5, x0
                fmv.w.x f6, x0
                fmv.w.x f7, x0
                fmv.w.x f8, x0
                fmv.w.x f9, x0
                fmv.w.x f10, x0
                fmv.w.x f11, x0
                fmv.w.x f12, x0
                fmv.w.x f13, x0
                fmv.w.x f14, x0
                fmv.w.x f15, x0
                fmv.w.x f16, x0
                fmv.w.x f17, x0
                fmv.w.x f18, x0
                fmv.w.x f19, x0
                fmv.w.x f20, x0
                fmv.w.x f21, x0
                fmv.w.x f22, x0
                fmv.w.x f23, x0
                fmv.w.x f24, x0
                fmv.w.x f25, x0
                fmv.w.x f26, x0
                fmv.w.x f27, x0
                fmv.w.x f28, x0
                fmv.w.x f29, x0
                fmv.w.x f30, x0
                fmv.w.x f31, x0
            .endm

            .macro CLEAR_FP_STATE
                CLEAR_FLOAT_REGS
                fscsr x0, x0
            .endm

            .endif"#
        )
    };
}
#[cfg(target_pointer_width = "32")]
macro_rules! include_asm_macros {
    () => {
        concat!(
            __asm_macros!(),
            __privilege_asm_macros!(),
            r#"
            .ifndef REGS_MACROS_FLAG
            .equ REGS_MACROS_FLAG, 1

            .macro PUSH_POP_GENERAL_REGS, op
                \op ra, sp, 1
                \op gp, sp, 3
                \op tp, sp, 4
                \op t0, sp, 5
                \op t1, sp, 6
                \op t2, sp, 7
                \op s0, sp, 8
                \op s1, sp, 9
                \op a0, sp, 10
                \op a1, sp, 11
                \op a2, sp, 12
                \op a3, sp, 13
                \op a4, sp, 14
                \op a5, sp, 15
                \op a6, sp, 16
                \op a7, sp, 17
                \op s2, sp, 18
                \op s3, sp, 19
                \op s4, sp, 20
                \op s5, sp, 21
                \op s6, sp, 22
                \op s7, sp, 23
                \op s8, sp, 24
                \op s9, sp, 25
                \op s10, sp, 26
                \op s11, sp, 27
                \op t3, sp, 28
                \op t4, sp, 29
                \op t5, sp, 30
                \op t6, sp, 31
            .endm

            .macro PUSH_GENERAL_REGS
                PUSH_POP_GENERAL_REGS STR
            .endm
            .macro RESTORE_KERNEL_CONTEXT
                PUSH_POP_GENERAL_REGS LDR
            .endm
            .macro RESTORE_USER_CONTEXT
                PUSH_POP_GENERAL_REGS LDR
            .endm

            .endif"#
        )
    };
}

#[cfg(target_pointer_width = "64")]
macro_rules! __asm_macros {
    () => {
        r#"
        .ifndef XLENB
        .equ XLENB, 8

        .macro LDR rd, rs, off
            ld \rd, \off*XLENB(\rs)
        .endm
        .macro STR rs2, rs1, off
            sd \rs2, \off*XLENB(\rs1)
        .endm
        .macro LW rd, mem
            ld \rd, \mem
        .endm
        .macro SW rs, mem
            sd \rs, \mem
        .endm
        // RV64 trap frames need no alignment tail words.
        .macro ZERO_TRAPFRAME_TAIL
        .endm

        .macro _asm_extable, from, to
            .pushsection __ex_table, "a"
            .balign 4
            .word   \from - _ex_table_start
            .word   \to - _ex_table_start
            .popsection
        .endm

        .endif"#
    };
}

#[cfg(feature = "fp-simd")]
#[cfg(target_pointer_width = "64")]
macro_rules! include_fp_asm_macros {
    () => {
        concat!(
            __asm_macros!(),
            __privilege_asm_macros!(),
            r#"
            .ifndef FP_MACROS_FLAG
            .equ FP_MACROS_FLAG, 1

            .macro PUSH_POP_FLOAT_REGS, op, base
                .attribute arch, "rv64gc"
                \op f0, 0 * 8(\base)
                \op f1, 1 * 8(\base)
                \op f2, 2 * 8(\base)
                \op f3, 3 * 8(\base)
                \op f4, 4 * 8(\base)
                \op f5, 5 * 8(\base)
                \op f6, 6 * 8(\base)
                \op f7, 7 * 8(\base)
                \op f8, 8 * 8(\base)
                \op f9, 9 * 8(\base)
                \op f10, 10 * 8(\base)
                \op f11, 11 * 8(\base)
                \op f12, 12 * 8(\base)
                \op f13, 13 * 8(\base)
                \op f14, 14 * 8(\base)
                \op f15, 15 * 8(\base)
                \op f16, 16 * 8(\base)
                \op f17, 17 * 8(\base)
                \op f18, 18 * 8(\base)
                \op f19, 19 * 8(\base)
                \op f20, 20 * 8(\base)
                \op f21, 21 * 8(\base)
                \op f22, 22 * 8(\base)
                \op f23, 23 * 8(\base)
                \op f24, 24 * 8(\base)
                \op f25, 25 * 8(\base)
                \op f26, 26 * 8(\base)
                \op f27, 27 * 8(\base)
                \op f28, 28 * 8(\base)
                \op f29, 29 * 8(\base)
                \op f30, 30 * 8(\base)
                \op f31, 31 * 8(\base)
            .endm

            .macro PUSH_FLOAT_REGS, base
                PUSH_POP_FLOAT_REGS fsd, \base
            .endm

            .macro POP_FLOAT_REGS, base
                PUSH_POP_FLOAT_REGS fld, \base
            .endm

            .macro CLEAR_FLOAT_REGS, base
                fmv.d.x f0, x0
                fmv.d.x f1, x0
                fmv.d.x f2, x0
                fmv.d.x f3, x0
                fmv.d.x f4, x0
                fmv.d.x f5, x0
                fmv.d.x f5, x0
                fmv.d.x f6, x0
                fmv.d.x f7, x0
                fmv.d.x f8, x0
                fmv.d.x f9, x0
                fmv.d.x f10, x0
                fmv.d.x f11, x0
                fmv.d.x f12, x0
                fmv.d.x f13, x0
                fmv.d.x f14, x0
                fmv.d.x f15, x0
                fmv.d.x f16, x0
                fmv.d.x f17, x0
                fmv.d.x f18, x0
                fmv.d.x f19, x0
                fmv.d.x f20, x0
                fmv.d.x f21, x0
                fmv.d.x f22, x0
                fmv.d.x f23, x0
                fmv.d.x f24, x0
                fmv.d.x f25, x0
                fmv.d.x f26, x0
                fmv.d.x f27, x0
                fmv.d.x f28, x0
                fmv.d.x f29, x0
                fmv.d.x f30, x0
                fmv.d.x f31, x0
            .endm

            .macro CLEAR_FP_STATE
                CLEAR_FLOAT_REGS
            .endm

            .endif"#
        )
    };
}

#[cfg(target_pointer_width = "64")]
macro_rules! include_asm_macros {
    () => {
        concat!(
            __asm_macros!(),
            __privilege_asm_macros!(),
            r#"
            .ifndef REGS_MACROS_FLAG
            .equ REGS_MACROS_FLAG, 1

            .macro PUSH_POP_GENERAL_REGS, op
                \op ra, sp, 1
                \op gp, sp, 3
                \op tp, sp, 4
                \op t0, sp, 5
                \op t1, sp, 6
                \op t2, sp, 7
                \op s0, sp, 8
                \op s1, sp, 9
                \op a0, sp, 10
                \op a1, sp, 11
                \op a2, sp, 12
                \op a3, sp, 13
                \op a4, sp, 14
                \op a5, sp, 15
                \op a6, sp, 16
                \op a7, sp, 17
                \op s2, sp, 18
                \op s3, sp, 19
                \op s4, sp, 20
                \op s5, sp, 21
                \op s6, sp, 22
                \op s7, sp, 23
                \op s8, sp, 24
                \op s9, sp, 25
                \op s10, sp, 26
                \op s11, sp, 27
                \op t3, sp, 28
                \op t4, sp, 29
                \op t5, sp, 30
                \op t6, sp, 31
            .endm

            .macro PUSH_GENERAL_REGS
                PUSH_POP_GENERAL_REGS STR
            .endm
            .macro RESTORE_KERNEL_CONTEXT
                PUSH_POP_GENERAL_REGS LDR
            .endm
            .macro RESTORE_USER_CONTEXT
                PUSH_POP_GENERAL_REGS LDR
            .endm

            .endif"#
        )
    };
}
