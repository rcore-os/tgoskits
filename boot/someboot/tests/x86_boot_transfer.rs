//! Execute the register and stack transfer in an isolated, non-returning
//! child. No page table, privileged instruction or firmware is involved.
#![cfg(all(target_arch = "x86_64", target_os = "linux"))]

use std::{
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

static EXPECTED_TOP: AtomicUsize = AtomicUsize::new(0);
const SECOND: usize = 0x99aa_bbcc_ddee_ff00;

#[unsafe(naked)]
unsafe extern "sysv64" fn receiver(_first: usize, _second: usize) -> ! {
    core::arch::naked_asm!(
        "mov rdx, rsp",
        "mov rcx, [rsp]",
        "mov r8, rbp",
        "pushfq",
        "pop r9",
        "jmp {}",
        sym observe,
    )
}

extern "sysv64" fn observe(
    first: usize,
    second: usize,
    sp: usize,
    slot: usize,
    bp: usize,
    flags: usize,
) -> ! {
    let ok = first == 0x1122_3344_5566_7788
        && second == SECOND
        && sp + 8 == EXPECTED_TOP.load(Ordering::Relaxed)
        && sp % 16 == 8
        && slot == 0
        && bp == 0
        && flags & (1 << 10) == 0;
    std::process::exit(if ok { 42 } else { 1 })
}

#[test]
fn x86_transfer_enters_once_on_the_supplied_stack() {
    const CHILD: &str = "SOMEBOOT_X86_STACK_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let stack = vec![u128::MAX; 65536].leak();
        let top = stack.as_mut_ptr_range().end as usize;
        assert_ne!(stack[stack.len() - 1] >> 64, 0);
        EXPECTED_TOP.store(top, Ordering::Relaxed);
        // SAFETY: this process exits in the receiver. The exclusive 1 MiB
        // stack is 16-byte aligned, and both arguments are opaque integers.
        unsafe {
            ax_cpu::boot::jump_to_with_args(
                receiver as *const () as usize,
                top,
                0x1122_3344_5566_7788,
                SECOND,
            )
        }
    }
    let status = Command::new(std::env::current_exe().unwrap())
        .env(CHILD, "1")
        .args(["--exact", "x86_transfer_enters_once_on_the_supplied_stack"])
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(42));
}
