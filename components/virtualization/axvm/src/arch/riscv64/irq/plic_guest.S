// VS test payload. The host supplies the controller window and the actual
// source from the active DTB. The second claim is left active for teardown.
.pushsection .rodata.axvm_plic_guest, "a"
.option push
.option norelax
.option norvc
.balign 4
.global axvm_plic_guest_start
axvm_plic_guest_start:
    li s0, 0x40010000
    li t0, 1
    sd t0, 0(s0)              // Ready for guest PLIC address and source.
1:  ld t1, 8(s0)
    bne t1, t0, 1b
    fence r, rw
    ld s1, 16(s0)
    ld s2, 24(s0)
    slli t1, s2, 2
    add t1, t1, s1
    sw t0, 0(t1)              // Priority 1.
    li t1, 0x2080
    add t1, t1, s1
    sll t2, t0, s2
    sw t2, 0(t1)              // Enable in vCPU 0's S-mode context.
    li t1, 0x201000
    add s3, s1, t1
    sw zero, 0(s3)
    li t0, 512
    csrw sie, t0
    li s4, 2
    fence iorw, iorw
    sd s4, 0(s0)              // Armed.
2:  csrr t0, sip
    andi t0, t0, 512
    bnez t0, 3f
    wfi
    j 2b
3:  lw t1, 4(s3)
    bne t1, s2, 5f
    addi s4, s4, 1
    fence iorw, iorw
    sd s4, 0(s0)              // 3 or 5. Only the first claim gets EOI.
    li t1, 5
    beq s4, t1, 6f
4:  ld t0, 8(s0)
    bltu t0, s4, 4b
    fence iorw, iorw
    sw s2, 4(s3)              // Guest EOI.
    addi s4, s4, 1
    beq t0, s4, 2b            // A new request was queued before EOI.
    lw t1, 4(s3)
    bnez t1, 5f               // No new physical request yet.
    fence iorw, iorw
    sd s4, 0(s0)              // 4. Ready for another claim.
    j 2b
5:  li t0, -1
    sd t0, 0(s0)
6:  j 6b
.global axvm_plic_guest_end
axvm_plic_guest_end:
.option pop
.popsection
