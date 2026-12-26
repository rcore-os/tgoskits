.section .text
.balign 64
.global trap_vector_base
trap_vector_base:
    // UnikernelTls keeps the CPU-area prefix in sscratch and task TLS in tp.
    // Preserve interrupted temporaries in the CPU-owned runtime anchor before
    // selecting a stack from sstatus.SPP.
    csrrw   t0, sscratch, t0
    sw      t1, %lo(__AX_CPU_AREA_ARCH_STATE_OFFSET + {entry_scratch1_offset})(t0)
    csrr    t1, sscratch
    sw      t1, %lo(__AX_CPU_AREA_ARCH_STATE_OFFSET + {entry_scratch0_offset})(t0)
    csrw    sscratch, t0

    csrr    t1, sstatus
    andi    t1, t1, 1 << 8
    beqz    t1, .Ltrap_from_user

    addi    sp, sp, -{trapframe_size}
    STR     zero, sp, 0
    STR     zero, sp, 34
    STR     zero, sp, 35
    PUSH_GENERAL_REGS
    lw      t1, %lo(__AX_CPU_AREA_ARCH_STATE_OFFSET + {entry_scratch0_offset})(t0)
    STR     t1, sp, 5
    lw      t1, %lo(__AX_CPU_AREA_ARCH_STATE_OFFSET + {entry_scratch1_offset})(t0)
    STR     t1, sp, 6
    addi    t1, sp, {trapframe_size}
    STR     t1, sp, 2
    j       .Ltrap_saved

.Ltrap_from_user:
    lw      t1, %lo(__AX_CPU_AREA_ARCH_STATE_OFFSET + {user_trap_frame_offset})(t0)
    STR     sp, t1, 2
    mv      sp, t1
    PUSH_GENERAL_REGS
    lw      t1, %lo(__AX_CPU_AREA_ARCH_STATE_OFFSET + {entry_scratch0_offset})(t0)
    STR     t1, sp, 5
    lw      t1, %lo(__AX_CPU_AREA_ARCH_STATE_OFFSET + {entry_scratch1_offset})(t0)
    STR     t1, sp, 6

.Ltrap_saved:
    csrr    t1, sepc
    csrr    t2, sstatus
    STR     t1, sp, 32
    STR     t2, sp, 33
    csrw    sscratch, t0
    .option push
    .option norelax
    lla     gp, __global_pointer$
    .option pop

    // CLIC mode lowers the interrupt level only on sret, and only while scause
    // keeps bit 31 set. Return to the next instruction at level zero so a task
    // switched inside the handler never runs with interrupts masked. Kernel
    // and user traps both need this self-sret before entering Rust.
    andi    t2, t2, 1 << 8
    bnez    t2, .Lclic_kernel_return
    la      t3, .Lexit_user
    j       .Lclic_level_pop
.Lclic_kernel_return:
    la      t3, .Ltrap_dispatch
.Lclic_level_pop:
    csrr    t0, stvec
    andi    t0, t0, 3
    li      t1, 3
    bne     t0, t1, .Lclic_ready
    csrr    t0, scause
    bgez    t0, .Lclic_ready
    li      t1, 0xff << 16
    not     t1, t1
    and     t0, t0, t1
    csrw    scause, t0
    csrr    t0, sstatus
    li      t1, 1 << 5
    not     t1, t1
    and     t0, t0, t1
    li      t1, 1 << 8
    or      t0, t0, t1
    csrw    sstatus, t0
    csrw    sepc, t3
    sret
.Lclic_ready:
    jr      t3

.Ltrap_dispatch:
    mv      a0, sp
    la      ra, .Ltrap_return
    j       riscv_trap_handler

.Lexit_user:
    csrr    t0, sscratch
    lw      sp, %lo(__AX_CPU_AREA_ARCH_STATE_OFFSET + {kernel_stack_pointer_offset})(t0)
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
    csrr    t0, sscratch
    sw      sp, %lo(__AX_CPU_AREA_ARCH_STATE_OFFSET + {kernel_stack_pointer_offset})(t0)
    sw      a0, %lo(__AX_CPU_AREA_ARCH_STATE_OFFSET + {user_trap_frame_offset})(t0)
    mv      sp, a0

.Ltrap_return:
    LDR     t0, sp, 32
    LDR     t1, sp, 33
    csrw    sepc, t0
    csrw    sstatus, t1
    andi    t2, t1, 1 << 8
    beqz    t2, .Lrestore_user_context
    RESTORE_KERNEL_CONTEXT
    j       .Lrestore_context_done
.Lrestore_user_context:
    RESTORE_USER_CONTEXT
.Lrestore_context_done:
    LDR     sp, sp, 2
    sret
