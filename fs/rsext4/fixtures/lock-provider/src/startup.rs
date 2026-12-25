#[cfg(target_arch = "riscv64")]
core::arch::global_asm!(
    r#"
    .section .text.entry
    .globl _start
    .type _start, @function
_start:
    .option push
    .option norelax
    la gp, __global_pointer$
    .option pop
    la sp, __stack_top
    la t0, __bss_start
    la t1, __bss_end
1:
    bgeu t0, t1, 2f
    sd zero, 0(t0)
    addi t0, t0, 8
    j 1b
2:
    # Keep all delegated supervisor interrupt sources masked while the fixture
    # runs; the IRQ-save check explicitly toggles global SIE with no source on.
    csrw sie, zero
    csrc sstatus, 2
    call fixture_main
3:
    wfi
    j 3b
    .size _start, . - _start
"#
);

#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(
    r#"
    .section .text.entry,"ax"
    .global _start
    .type _start,@function
_start:
    lea rsp, [rip + __stack_top]
    lea rdi, [rip + __bss_start]
    lea rcx, [rip + __bss_end]
    sub rcx, rdi
    shr rcx, 3
    xor eax, eax
    cld
    rep stosq
    call fixture_main
1:
    cli
    hlt
    jmp 1b
"#
);
