//! Machine counters. The peripheral clock frequency belongs to the platform.

/// Samples the complete machine cycle counter across a possible low-word rollover.
pub fn read_cycle() -> u64 {
    loop {
        let high: u32;
        let low: u32;
        let check: u32;
        // SAFETY: The three read-only CSR accesses execute on this hart.
        unsafe {
            core::arch::asm!("csrr {high}, mcycleh", "csrr {low}, mcycle", "csrr {check}, mcycleh",
                high = out(reg) high, low = out(reg) low, check = out(reg) check, options(nostack, nomem));
        }
        if high == check {
            return u64::from(high) << 32 | u64::from(low);
        }
    }
}
