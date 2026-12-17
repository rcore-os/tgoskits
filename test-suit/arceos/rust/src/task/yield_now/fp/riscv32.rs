//! fs0 is callee-saved by the RISC-V single-precision floating-point ABI.
#[inline(always)]
pub(super) fn read() -> u32 {
    let bits;
    // SAFETY: reads one FP register without accessing memory.
    unsafe {
        core::arch::asm!("fmv.x.w {bits}, fs0", bits = out(reg) bits, options(nomem, nostack));
    }
    bits
}

#[inline(always)]
pub(super) fn write(bits: u32) {
    // SAFETY: the shared probe restores the entry value before returning.
    unsafe {
        core::arch::asm!("fmv.w.x fs0, {bits}", bits = in(reg) bits, out("fs0") _, options(nomem, nostack));
    }
}

pub(super) fn value(_: u32, index: usize) -> u32 {
    0x3f80_0000 + index as u32
}

pub(super) fn matches(actual: u32, expected: u32) -> bool {
    actual == expected
}

#[inline(always)]
fn read_fcsr() -> u32 {
    let bits;
    // SAFETY: reads the floating-point control and status register only.
    unsafe {
        core::arch::asm!("frcsr {bits}", bits = out(reg) bits, options(nomem, nostack));
    }
    bits
}

#[inline(always)]
fn write_fcsr(bits: u32) {
    // SAFETY: the caller restores the saved value before returning.
    unsafe {
        core::arch::asm!("fscsr x0, {bits}", bits = in(reg) bits, options(nomem, nostack));
    }
}

/// A fresh task starts with `FS::Initial`, which must not inherit the previous
/// task's rounding mode or exception flags.
pub(super) fn check_initial_state_reset() {
    let saved = read_fcsr();
    // Round toward negative infinity with the inexact flag accumulated.
    write_fcsr((2 << 5) | 1);
    let observed = std::thread::spawn(read_fcsr).join().unwrap();
    write_fcsr(saved);
    assert_eq!(
        observed & 0xff,
        0,
        "fresh task inherited the previous task's fcsr"
    );
}
