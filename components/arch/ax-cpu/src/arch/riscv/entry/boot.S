// Supervisor boot entry shares native integer save/restore macros.
.section .text.__ax_cpu_riscv_boot_vector, "ax"
.balign 4
.global __ax_cpu_riscv_boot_vector
__ax_cpu_riscv_boot_vector:
    addi sp, sp, -{frame_size}
    SW zero, 0(sp)
    PUSH_GENERAL_REGS
    addi t0, sp, {frame_size}
    SW t0, {sp}(sp)
    PRIV_CSRR_STATUS t0
    SW t0, {status}(sp)
    PRIV_CSRR_EPC t0
    SW t0, {pc}(sp)
    PRIV_CSRR_CAUSE t0
    SW t0, {cause}(sp)
    PRIV_CSRR_TVAL t0
    SW t0, {value}(sp)
    mv a0, sp
    call {dispatch}
    LW t0, {pc}(sp)
    PRIV_CSRW_EPC t0
    LW t0, {status}(sp)
    PRIV_CSRW_STATUS t0
    RESTORE_KERNEL_CONTEXT
    LW sp, {sp}(sp)
    PRIV_RETURN_FROM_TRAP
