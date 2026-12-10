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
