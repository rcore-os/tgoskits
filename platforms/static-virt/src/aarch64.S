.section .text.boot, "ax"
.global _start
_start:
    msr daifset, #0xf
    ldr x1, =_boot_stack_top
    mov sp, x1
    ldr x1, =_sbss
    ldr x2, =_ebss
1:
    cmp x1, x2
    b.hs 2f
    str xzr, [x1], #8
    b 1b
2:
    b static_virt_boot
