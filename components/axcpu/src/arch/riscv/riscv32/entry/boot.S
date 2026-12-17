// Supervisor boot entry shares native integer save/restore macros.
.section .text.__ax_cpu_riscv_boot_vector, "ax"
.balign 64
.global __ax_cpu_riscv_boot_vector
__ax_cpu_riscv_boot_vector:
    addi sp, sp, -{frame_size}
    sw zero, 0(sp)
    PUSH_GENERAL_REGS
    addi t0, sp, {frame_size}
    sw t0, {sp}(sp)
    csrr t0, sstatus
    sw t0, {status}(sp)
    csrr t0, sepc
    sw t0, {pc}(sp)
    csrr t0, scause
    sw t0, {cause}(sp)
    csrr t0, stval
    sw t0, {value}(sp)
    mv a0, sp
    call {dispatch}
    lw t0, {pc}(sp)
    csrw sepc, t0
    lw t0, {status}(sp)
    csrw sstatus, t0
    RESTORE_KERNEL_CONTEXT
    lw sp, {sp}(sp)
    sret
