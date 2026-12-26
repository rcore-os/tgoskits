.global _start
.type _start, %function
_start:
    mv a0, sp
    call init_main
    li a7, 93
    ecall
1:
    j 1b
