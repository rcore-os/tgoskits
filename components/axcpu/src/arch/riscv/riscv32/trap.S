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
    sw      t0, %lo(__AX_CPU_TASK_ARCH_STATE_OFFSET + {thread_scratch0_offset})(tp)
    sw      t1, %lo(__AX_CPU_TASK_ARCH_STATE_OFFSET + {thread_scratch1_offset})(tp)
    lw      t0, %lo(__AX_CPU_TASK_CPU_BASE_OFFSET)(tp)
    addi    sp, sp, -{trapframe_size}
    // PUSH_GENERAL_REGS deliberately skips architectural x0. Initialize that
    // storage before Rust borrows RawTrapFrame as a complete typed value.
    STR     zero, sp, 0
    STR     zero, sp, 34
    STR     zero, sp, 35
    PUSH_GENERAL_REGS
    lw      t1, %lo(__AX_CPU_TASK_ARCH_STATE_OFFSET + {thread_scratch0_offset})(tp)
    STR     t1, sp, 5           // tf.regs.t0
    lw      t1, %lo(__AX_CPU_TASK_ARCH_STATE_OFFSET + {thread_scratch1_offset})(tp)
    STR     t1, sp, 6           // tf.regs.t1
    addi    t1, sp, {trapframe_size}
    STR     t1, sp, 2           // tf.regs.sp
    j       .Ltrap_saved

.Ltrap_from_user:
    // User trap: tp is now the trusted kernel current header and sscratch
    // retains the untrusted user tp until it is copied into UserContext.
    sw      t0, %lo(__AX_CPU_TASK_ARCH_STATE_OFFSET + {thread_scratch0_offset})(tp)
    sw      t1, %lo(__AX_CPU_TASK_ARCH_STATE_OFFSET + {thread_scratch1_offset})(tp)
    lw      t0, %lo(__AX_CPU_TASK_CPU_BASE_OFFSET)(tp)
    lw      t1, %lo(__AX_CPU_AREA_ARCH_STATE_OFFSET + {user_trap_frame_offset})(t0)
    STR     sp, t1, 2           // tf.regs.sp
    mv      sp, t1
    PUSH_GENERAL_REGS
    csrr    t1, sscratch
    STR     t1, sp, 4           // tf.regs.tp
    csrw    sscratch, zero
    lw      t1, %lo(__AX_CPU_TASK_ARCH_STATE_OFFSET + {thread_scratch0_offset})(tp)
    STR     t1, sp, 5           // tf.regs.t0
    lw      t1, %lo(__AX_CPU_TASK_ARCH_STATE_OFFSET + {thread_scratch1_offset})(tp)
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

    // CLIC mode lowers the interrupt level only on sret, and only while scause
    // keeps bit 31 set. Return to the next instruction at level zero so a task
    // switched inside the handler never runs with interrupts masked. Kernel
    // and user traps both need this self-sret before entering Rust.
    andi    t2, t2, 1 << 8      // sstatus.SPP == 1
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
    // Return from UserContext::run on the saved kernel continuation. Access
    // CPU state only through the trusted current header recovered into tp.
    lw      t0, %lo(__AX_CPU_TASK_CPU_BASE_OFFSET)(tp)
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

    // Publish both sides of the handoff through the CPU area bound to the
    // trusted kernel current header.
    lw      t0, %lo(__AX_CPU_TASK_CPU_BASE_OFFSET)(tp)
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
