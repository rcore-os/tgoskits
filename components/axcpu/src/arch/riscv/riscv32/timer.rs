//! CPU view of the platform time counter.

#[cfg(target_pointer_width = "64")]
#[inline]
pub fn read_counter() -> u64 {
    let ticks;
    // SAFETY: the supervisor execution environment grants access to time.
    // Reading this CSR does not change timer or interrupt state.
    unsafe {
        core::arch::asm!("csrr {ticks}, time", ticks = out(reg) ticks, options(nomem, nostack));
    }
    ticks
}

/// Reads the 64-bit time CSR. Its frequency is supplied by the platform.
#[cfg(target_pointer_width = "32")]
#[inline]
pub fn read_counter() -> u64 {
    loop {
        let high: u32;
        let low: u32;
        let high_again: u32;
        // SAFETY: time/timeh are read-only counters granted by the SEE.
        unsafe {
            core::arch::asm!("csrr {high}, timeh", high = out(reg) high, options(nomem, nostack));
            core::arch::asm!("csrr {low}, time", low = out(reg) low, options(nomem, nostack));
            core::arch::asm!("csrr {high_again}, timeh", high_again = out(reg) high_again, options(nomem, nostack));
        }
        if high == high_again {
            return (u64::from(high) << 32) | u64::from(low);
        }
    }
}

#[cfg(target_pointer_width = "64")]
#[inline]
pub fn read_cycle_counter() -> u64 {
    let value;
    // SAFETY: the supervisor execution environment grants fixed-counter access.
    unsafe {
        core::arch::asm!("csrr {}, cycle", out(reg) value, options(nostack));
    }
    value
}

/// Reads the architectural fixed cycle counter granted by the execution environment.
#[cfg(target_pointer_width = "32")]
#[inline]
pub fn read_cycle_counter() -> u64 {
    loop {
        let high: u32;
        let low: u32;
        let high_again: u32;
        // SAFETY: cycle/cycleh are read-only counters granted by the SEE.
        unsafe {
            core::arch::asm!("csrr {high}, cycleh", high = out(reg) high, options(nostack));
            core::arch::asm!("csrr {low}, cycle", low = out(reg) low, options(nostack));
            core::arch::asm!("csrr {high_again}, cycleh", high_again = out(reg) high_again, options(nostack));
        }
        if high == high_again {
            return (u64::from(high) << 32) | u64::from(low);
        }
    }
}

#[cfg(target_pointer_width = "64")]
#[inline]
pub fn read_instruction_counter() -> u64 {
    let value;
    // SAFETY: the supervisor execution environment grants fixed-counter access.
    unsafe {
        core::arch::asm!("csrr {}, instret", out(reg) value, options(nostack));
    }
    value
}

/// Reads the architectural fixed retired-instruction counter granted by the execution environment.
#[cfg(target_pointer_width = "32")]
#[inline]
pub fn read_instruction_counter() -> u64 {
    loop {
        let high: u32;
        let low: u32;
        let high_again: u32;
        // SAFETY: instret/instreth are read-only counters granted by the SEE.
        unsafe {
            core::arch::asm!("csrr {high}, instreth", high = out(reg) high, options(nostack));
            core::arch::asm!("csrr {low}, instret", low = out(reg) low, options(nostack));
            core::arch::asm!("csrr {high_again}, instreth", high_again = out(reg) high_again, options(nostack));
        }
        if high == high_again {
            return (u64::from(high) << 32) | u64::from(low);
        }
    }
}

/// Returns whether supervisor timer interrupt delivery is locally enabled.
pub fn irq_enabled() -> bool {
    if crate::boot::clic_active() {
        return crate::boot::clic_input_enabled(crate::boot::CLIC_TIMER_INPUT);
    }
    let sie: usize;
    // SAFETY: supervisor code may read its local interrupt enable bank.
    unsafe {
        core::arch::asm!("csrr {}, sie", out(reg) sie, options(nostack));
    }
    sie & (1 << 5) != 0
}

/// Changes supervisor timer interrupt delivery without changing global SIE.
///
/// # Safety
/// Before enabling, the platform must install a matching handler and retain
/// the timer source owner until delivery is disabled and acknowledged.
pub unsafe fn set_irq_enabled(enabled: bool) {
    if crate::boot::clic_active() {
        crate::boot::set_clic_input_enabled(crate::boot::CLIC_TIMER_INPUT, enabled);
        return;
    }
    // SAFETY: only the caller-owned supervisor timer source is modified.
    unsafe {
        if enabled {
            core::arch::asm!("csrs sie, {}", in(reg) 1usize << 5, options(nostack));
        } else {
            core::arch::asm!("csrc sie, {}", in(reg) 1usize << 5, options(nostack));
        }
    }
}
