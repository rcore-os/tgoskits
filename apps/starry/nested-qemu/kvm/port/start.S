.section .reset,"ax"
.code16
    ljmp $0xf000, $0
.section .boot,"ax"
.code16
start:
    cli
    cld
    xor %ax,%ax
    mov %ax,%ds
    lgdt %cs:gdt_ptr-start
    mov %cr0,%eax
    or $1,%eax
    mov %eax,%cr0
    ljmpl $8,$protected
.balign 8
gdt:
    .quad 0
    .quad 0x00cf9b000000ffff
    .quad 0x00cf93000000ffff
gdt_ptr:
    .word 23
    .long gdt
.code32
protected:
    mov $16,%eax
    mov %ax,%ss
    mov %ax,%ds
    mov %ax,%es
    mov %ax,%fs
    mov %ax,%gs
    mov $0x80000,%esp
    mov $__bss_start,%edi
    mov $__bss_size,%ecx
    xor %eax,%eax
    rep stosb
    mov $__data_rom,%esi
    mov $__data_start,%edi
    mov $__data_size,%ecx
    rep movsb
    call kernel
    jmp fail
.text
.global switch_task
switch_task:
    push %ebp
    push %ebx
    push %esi
    push %edi
    mov pxCurrentTCB,%eax
    mov %esp,(%eax)
    call vTaskSwitchContext
.global first_task
first_task:
    mov pxCurrentTCB,%eax
    mov (%eax),%esp
    pop %edi
    pop %esi
    pop %ebx
    pop %ebp
    ret
.section .note.GNU-stack,"",@progbits
