# EFI enters with RSP + 8 aligned. Keep both System V call sites aligned.
# Save EFI nonvolatile registers that System V permits either callee to change.
sub rsp, 200
.irp reg, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15
    movdqa [rsp + 16 * (\reg - 6)], xmm\reg
.endr
mov [rsp + 160], rdi
mov [rsp + 168], rsi
mov [rsp + 176], rcx
mov [rsp + 184], rdx

call {relocate}
test al, al
jnz 2f
mov rax, {load_error}
jmp 3f
2:
mov rdi, [rsp + 176]
mov rsi, [rsp + 184]
call {entry}
3:

# The status stays in RAX while the firmware context is restored.
mov rdi, [rsp + 160]
mov rsi, [rsp + 168]
.irp reg, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15
    movdqa xmm\reg, [rsp + 16 * (\reg - 6)]
.endr
add rsp, 200
ret
