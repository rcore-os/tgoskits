/* Single-hart M-mode image. The platform linker script supplies the stack and BSS bounds. */
.section .head.text,"ax"
.global _start
_start:
    csrci mstatus, 8
    csrr t0, mhartid
    bnez t0, .Lpark_secondary
    .option push
    .option norelax
    la sp, __stack_top
    la gp, __global_pointer$
    la t0, __bss_start
    la t1, __bss_end
    .option pop
1:
    bgeu t0, t1, 2f
    sw zero, 0(t0)
    addi t0, t0, 4
    j 1b
2:
    tail __someboot_main

.Lpark_secondary:
    wfi
    j .Lpark_secondary
