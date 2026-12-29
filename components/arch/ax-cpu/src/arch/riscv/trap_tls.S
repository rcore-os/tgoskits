.section .text
.balign 4
.global trap_vector_base
trap_vector_base:
    // UnikernelTls keeps the CPU-area prefix in sscratch and task TLS in tp.
    // Preserve interrupted temporaries in the CPU-owned runtime anchor before
    // selecting a stack from the saved privileged status.
    PRIV_SWAP_SCRATCH t0
    SW      t1, %lo(__AX_CPU_AREA_ARCH_STATE_OFFSET + {entry_scratch1_offset})(t0)
    PRIV_CSRR_SCRATCH t1
    SW      t1, %lo(__AX_CPU_AREA_ARCH_STATE_OFFSET + {entry_scratch0_offset})(t0)
    PRIV_CSRW_SCRATCH t0

    PRIV_CSRR_STATUS t1
    PRIV_BRANCH_IF_USER t1, t1, .Ltrap_from_user

    addi    sp, sp, -{trapframe_size}
    STR     zero, sp, 0
    ZERO_TRAPFRAME_TAIL
    PUSH_GENERAL_REGS
    LW      t1, %lo(__AX_CPU_AREA_ARCH_STATE_OFFSET + {entry_scratch0_offset})(t0)
    STR     t1, sp, 5
    LW      t1, %lo(__AX_CPU_AREA_ARCH_STATE_OFFSET + {entry_scratch1_offset})(t0)
    STR     t1, sp, 6
    addi    t1, sp, {trapframe_size}
    STR     t1, sp, 2
    j       .Ltrap_saved

.Ltrap_from_user:
    LW      t1, %lo(__AX_CPU_AREA_ARCH_STATE_OFFSET + {user_trap_frame_offset})(t0)
    STR     sp, t1, 2
    mv      sp, t1
    PUSH_GENERAL_REGS
    LW      t1, %lo(__AX_CPU_AREA_ARCH_STATE_OFFSET + {entry_scratch0_offset})(t0)
    STR     t1, sp, 5
    LW      t1, %lo(__AX_CPU_AREA_ARCH_STATE_OFFSET + {entry_scratch1_offset})(t0)
    STR     t1, sp, 6

.Ltrap_saved:
    PRIV_CSRR_EPC t1
    PRIV_CSRR_STATUS t2
    STR     t1, sp, 32
    STR     t2, sp, 33
    PRIV_CSRW_SCRATCH t0
    .option push
    .option norelax
    lla     gp, __global_pointer$
    .option pop

    PRIV_BRANCH_IF_USER t2, t2, .Lexit_user
    mv      a0, sp
    la      ra, .Ltrap_return
    j       riscv_trap_handler

.Lexit_user:
    PRIV_CSRR_SCRATCH t0
    LW      sp, %lo(__AX_CPU_AREA_ARCH_STATE_OFFSET + {kernel_stack_pointer_offset})(t0)
    LDR     s0, sp, 0
    LDR     s1, sp, 1
    LDR     s2, sp, 2
    LDR     s3, sp, 3
    LDR     s4, sp, 4
    LDR     s5, sp, 5
    LDR     s6, sp, 6
    LDR     s7, sp, 7
    LDR     s8, sp, 8
    LDR     s9, sp, 9
    LDR     s10, sp, 10
    LDR     s11, sp, 11
    LDR     ra, sp, 12
    LDR     gp, sp, 13
    LDR     tp, sp, 14
    addi    sp, sp, 16 * XLENB
    ret

.global enter_user
enter_user:
    addi    sp, sp, -16 * XLENB
    STR     s0, sp, 0
    STR     s1, sp, 1
    STR     s2, sp, 2
    STR     s3, sp, 3
    STR     s4, sp, 4
    STR     s5, sp, 5
    STR     s6, sp, 6
    STR     s7, sp, 7
    STR     s8, sp, 8
    STR     s9, sp, 9
    STR     s10, sp, 10
    STR     s11, sp, 11
    STR     ra, sp, 12
    STR     gp, sp, 13
    STR     tp, sp, 14
    PRIV_CSRR_SCRATCH t0
    SW      sp, %lo(__AX_CPU_AREA_ARCH_STATE_OFFSET + {kernel_stack_pointer_offset})(t0)
    SW      a0, %lo(__AX_CPU_AREA_ARCH_STATE_OFFSET + {user_trap_frame_offset})(t0)
    mv      sp, a0

.Ltrap_return:
    LDR     t0, sp, 32
    LDR     t1, sp, 33
    PRIV_CSRW_EPC t0
    PRIV_CSRW_STATUS t1
    PRIV_BRANCH_IF_USER t1, t2, .Lrestore_user_context
    RESTORE_KERNEL_CONTEXT
    j       .Lrestore_context_done
.Lrestore_user_context:
    RESTORE_USER_CONTEXT
.Lrestore_context_done:
    LDR     sp, sp, 2
    PRIV_RETURN_FROM_TRAP
