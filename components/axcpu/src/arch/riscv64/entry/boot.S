// Supervisor boot entry shares native integer save/restore macros.
.section .text.__ax_cpu_riscv_boot_vector, "ax"
.balign 64
.global __ax_cpu_riscv_boot_vector
__ax_cpu_riscv_boot_vector:
    addi sp, sp, -{frame_size}
    REG_S   zero, sp, 0
    PUSH_GENERAL_REGS
    addi t0, sp, {frame_size}
    REG_S   t0, sp, {sp}
    csrr t0, sstatus
    REG_S   t0, sp, {status}
    csrr t0, sepc
    REG_S   t0, sp, {pc}
    csrr t0, scause
    REG_S   t0, sp, {cause}
    csrr t0, stval
    REG_S   t0, sp, {value}
    mv a0, sp
    call {dispatch}
    REG_L   t0, sp, {pc}
    csrw sepc, t0
    REG_L   t0, sp, {status}
    csrw sstatus, t0
    RESTORE_KERNEL_CONTEXT
    REG_L   sp, sp, {sp}
    sret
