.section .text
.balign 64
.global trap_vector_base
trap_vector_base:
    // LinuxCurrent owns tp as the pinned execution-context header. In kernel
    // mode sscratch is zero; immediately before sret to user it carries the
    // kernel tp while user tp is live. This swap identifies the trap origin
    // without ever treating a userspace value as a CPU-area pointer.
    csrrw   tp, sscratch, tp
    bnez    tp, .Ltrap_from_user

    // Kernel trap: recover the interrupted current header and return
    // sscratch to its canonical zero state before any Rust can execute.
    csrr    tp, sscratch
    csrw    sscratch, zero
    REG_S   t0, tp, %lo(__AX_CPU_TASK_ARCH_STATE_OFFSET + {thread_scratch0_offset})
    REG_S   t1, tp, %lo(__AX_CPU_TASK_ARCH_STATE_OFFSET + {thread_scratch1_offset})
    REG_L   t0, tp, %lo(__AX_CPU_TASK_CPU_BASE_OFFSET)
    // DIAG: record interrupted sepc/scause/sp/sstatus before any stack use.
    .option push
    .option norelax
    lla     t0, __axcpu_trap_ring
    .option pop
    lw      t1, 0(t0)
    andi    t1, t1, 63
    slli    t1, t1, 4
    add     t0, t0, t1
    addi    t0, t0, 4
    csrr    t1, sepc
    sw      t1, 0(t0)
    csrr    t1, scause
    sw      t1, 4(t0)
    sw      sp, 8(t0)
    csrr    t1, sstatus
    sw      t1, 12(t0)
    .option push
    .option norelax
    lla     t0, __axcpu_trap_ring
    .option pop
    lw      t1, 0(t0)
    addi    t1, t1, 1
    sw      t1, 0(t0)
    addi    sp, sp, -{trapframe_size}
    // PUSH_GENERAL_REGS deliberately skips architectural x0. Initialize that
    // storage before Rust borrows RawTrapFrame as a complete typed value.
    STR     zero, sp, 0
    PUSH_GENERAL_REGS
    REG_L   t1, tp, %lo(__AX_CPU_TASK_ARCH_STATE_OFFSET + {thread_scratch0_offset})
    STR     t1, sp, 5           // tf.regs.t0
    REG_L   t1, tp, %lo(__AX_CPU_TASK_ARCH_STATE_OFFSET + {thread_scratch1_offset})
    STR     t1, sp, 6           // tf.regs.t1
    addi    t1, sp, {trapframe_size}
    STR     t1, sp, 2           // tf.regs.sp
    j       .Ltrap_saved

.Ltrap_from_user:
    // User trap: tp is now the trusted kernel current header and sscratch
    // retains the untrusted user tp until it is copied into UserContext.
    REG_S   t0, tp, %lo(__AX_CPU_TASK_ARCH_STATE_OFFSET + {thread_scratch0_offset})
    REG_S   t1, tp, %lo(__AX_CPU_TASK_ARCH_STATE_OFFSET + {thread_scratch1_offset})
    REG_L   t0, tp, %lo(__AX_CPU_TASK_CPU_BASE_OFFSET)
    REG_L   t1, t0, %lo(__AX_CPU_AREA_ARCH_STATE_OFFSET + {user_trap_frame_offset})
    STR     sp, t1, 2           // tf.regs.sp
    mv      sp, t1
    PUSH_GENERAL_REGS
    csrr    t1, sscratch
    STR     t1, sp, 4           // tf.regs.tp
    csrw    sscratch, zero
    REG_L   t1, tp, %lo(__AX_CPU_TASK_ARCH_STATE_OFFSET + {thread_scratch0_offset})
    STR     t1, sp, 5           // tf.regs.t0
    REG_L   t1, tp, %lo(__AX_CPU_TASK_ARCH_STATE_OFFSET + {thread_scratch1_offset})
    STR     t1, sp, 6           // tf.regs.t1

.Ltrap_saved:
    csrr    t1, sepc
    csrr    t2, sstatus
    STR     t1, sp, 32          // tf.sepc
    STR     t2, sp, 33          // tf.sstatus

    // Kernel Rust always sees the psABI global pointer, trusted kernel tp, and
    // canonical sscratch=0.
    csrw    sscratch, zero
    .option push
    .option norelax
    lla     gp, __global_pointer$
    .option pop

    andi    t2, t2, 1 << 8      // sstatus.SPP == 1
    beqz    t2, .Lexit_user

    mv      a0, sp
    la      ra, .Ltrap_return
    j       riscv_trap_handler

.Lexit_user:
    // Return from UserContext::run on the saved kernel continuation. Access
    // CPU state only through the trusted current header recovered into tp.
    REG_L   t0, tp, %lo(__AX_CPU_TASK_CPU_BASE_OFFSET)
    REG_L   sp, t0, %lo(__AX_CPU_AREA_ARCH_STATE_OFFSET + {kernel_stack_pointer_offset})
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

    // Publish both sides of the handoff through the CPU area bound to the
    // trusted kernel current header.
    REG_L   t0, tp, %lo(__AX_CPU_TASK_CPU_BASE_OFFSET)
    REG_S   sp, t0, %lo(__AX_CPU_AREA_ARCH_STATE_OFFSET + {kernel_stack_pointer_offset})
    REG_S   a0, t0, %lo(__AX_CPU_AREA_ARCH_STATE_OFFSET + {user_trap_frame_offset})
    mv      sp, a0

.Ltrap_return:
    LDR     t0, sp, 32
    LDR     t1, sp, 33
    // DIAG: record trap return (restored sepc, sentinel, restored sp, sstatus).
    .option push
    .option norelax
    lla     t2, __axcpu_trap_ring
    .option pop
    lw      t3, 0(t2)
    andi    t3, t3, 63
    slli    t3, t3, 4
    add     t2, t2, t3
    addi    t2, t2, 4
    sw      t0, 0(t2)
    li      t3, -1
    sw      t3, 4(t2)
    lw      t3, 8(sp)
    sw      t3, 8(t2)
    sw      t1, 12(t2)
    .option push
    .option norelax
    lla     t2, __axcpu_trap_ring
    .option pop
    lw      t3, 0(t2)
    addi    t3, t3, 1
    sw      t3, 0(t2)
    csrw    sepc, t0
    csrw    sstatus, t1

    andi    t2, t1, 1 << 8
    beqz    t2, .Lrestore_user_context
    // Kernel return retains canonical sscratch=0 and restores kernel gp/tp.
    csrw    sscratch, zero
    RESTORE_KERNEL_CONTEXT
    j       .Lrestore_context_done
.Lrestore_user_context:
    // Publish trusted kernel tp to sscratch before user tp is restored.
    csrw    sscratch, tp
    RESTORE_USER_CONTEXT
.Lrestore_context_done:
    LDR     sp, sp, 2
    sret

.section .bss.trap_dbg, "aw", @nobits
.balign 4
.global __axcpu_trap_ring
__axcpu_trap_ring:
    .space 4 + 64 * 16
.text
