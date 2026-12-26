.syntax unified
.arm
.section .text.boot, "ax"
.global _start
_start:
    cpsid if
    cps #0x13
    ldr sp, =_boot_stack_top
    mov r0, r2
    ldr r1, =_sbss
    ldr r2, =_ebss
    mov r3, #0
1:
    cmp r1, r2
    strlo r3, [r1], #4
    blo 1b
    b static_virt_boot

.align 5
.global static_virt_vectors
static_virt_vectors:
    b static_virt_bad_trap
    b static_virt_bad_trap
    b static_virt_bad_trap
    b static_virt_bad_trap
    b static_virt_bad_trap
    b static_virt_bad_trap
    b static_virt_irq
    b static_virt_bad_trap

static_virt_irq:
    sub lr, lr, #4
    srsdb sp!, #0x13
    cps #0x13
    push {r0-r4, r12, lr}
    and r4, sp, #7
    sub sp, sp, r4
    bl static_virt_handle_irq
    add sp, sp, r4
    pop {r0-r4, r12, lr}
    rfeia sp!

static_virt_bad_trap:
    cpsid if
    cps #0x13
    bic sp, sp, #7
    b static_virt_unexpected_trap
