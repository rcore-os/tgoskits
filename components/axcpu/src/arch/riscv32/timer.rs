//! RV32 machine-mode fixed counter access.

macro_rules! read_counter_pair {
    ($low:literal, $high:literal) => {{
        let mut high_before: u32;
        let mut low: u32;
        let mut high_after: u32;
        loop {
            // SAFETY: machine mode may read fixed counters; the high-low-high
            // sequence rejects a rollover between the two 32-bit halves.
            unsafe {
                core::arch::asm!(
                    concat!("csrr {high_before}, ", $high),
                    concat!("csrr {low}, ", $low),
                    concat!("csrr {high_after}, ", $high),
                    high_before = out(reg) high_before,
                    low = out(reg) low,
                    high_after = out(reg) high_after,
                    options(nomem, nostack),
                );
            }
            if high_before == high_after {
                break (u64::from(high_after) << 32) | u64::from(low);
            }
        }
    }};
}

/// Reads the architectural 64-bit time counter without tearing.
pub fn read_counter() -> u64 {
    read_counter_pair!("time", "timeh")
}

/// Reads the architectural 64-bit cycle counter without tearing.
pub fn read_cycle_counter() -> u64 {
    read_counter_pair!("cycle", "cycleh")
}

/// Reads the architectural 64-bit retired-instruction counter without tearing.
pub fn read_instruction_counter() -> u64 {
    read_counter_pair!("instret", "instreth")
}

/// Returns whether this hart can receive machine timer interrupts.
#[cfg(not(feature = "esp32p4-clic"))]
pub fn irq_enabled() -> bool {
    let mie: usize;
    // SAFETY: reading the current hart's interrupt-enable bank is side-effect free.
    unsafe { core::arch::asm!("csrr {}, mie", out(reg) mie, options(nomem, nostack)) }
    mie & (1 << 7) != 0
}

/// Changes machine timer interrupt delivery on this hart.
///
/// # Safety
/// The caller must own the timer source and have installed its trap handler.
#[cfg(not(feature = "esp32p4-clic"))]
pub unsafe fn set_irq_enabled(enabled: bool) {
    // SAFETY: the caller owns machine timer interrupt delivery.
    unsafe {
        if enabled {
            core::arch::asm!("csrs mie, {}", in(reg) 1usize << 7, options(nostack));
        } else {
            core::arch::asm!("csrc mie, {}", in(reg) 1usize << 7, options(nostack));
        }
    }
}

#[cfg(feature = "esp32p4-clic")]
const P4_CLIC_CFG: usize = 0x2080_0000;
#[cfg(feature = "esp32p4-clic")]
const P4_CLIC_INT_BASE: usize = 0x2080_1000;
#[cfg(feature = "esp32p4-clic")]
const P4_CLIC_THRESH: usize = 0x2080_0008;
#[cfg(feature = "esp32p4-clic")]
const P4_CLIC_TIMER_IRQ: usize = 7;
#[cfg(feature = "esp32p4-clic")]
const P4_CLIC_MNLBITS: u32 = 3;
#[cfg(feature = "esp32p4-clic")]
static P4_CLIC_TIMER_ALLOWED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

#[cfg(feature = "esp32p4-clic")]
fn p4_clic_timer_ctl() -> usize {
    P4_CLIC_INT_BASE + P4_CLIC_TIMER_IRQ * 4
}

/// Returns whether the P4 CLIC timer source is enabled.
#[cfg(feature = "esp32p4-clic")]
pub fn irq_enabled() -> bool {
    let ie = unsafe { core::ptr::read_volatile((p4_clic_timer_ctl() + 1) as *const u8) };
    ie & 1 != 0
}

#[cfg(feature = "esp32p4-clic")]
fn p4_clic_write_enable(enabled: bool) {
    let ctl = p4_clic_timer_ctl();
    let threshold = if enabled { 0u32 } else { 0xff };
    // SAFETY: the P4 CLIC register window is identity-mapped in machine mode.
    // Set MNLBITS=3 so bits [7:5] encode levels 1..=7; level 1 encodes as 0x3f.
    unsafe {
        let cfg = core::ptr::read_volatile(P4_CLIC_CFG as *const u32);
        core::ptr::write_volatile(P4_CLIC_CFG as *mut u32, (cfg & !0xf) | P4_CLIC_MNLBITS);
        core::ptr::write_volatile(P4_CLIC_THRESH as *mut u8, threshold as u8);
        core::arch::asm!("csrw 0x347, {}", in(reg) threshold, options(nostack));
        core::ptr::write_volatile((ctl + 2) as *mut u8, 0xc0);
        core::ptr::write_volatile((ctl + 3) as *mut u8, (1 << 5) | 0x1f);
        core::ptr::write_volatile((ctl + 1) as *mut u8, u8::from(enabled));
    }
}

/// Changes P4 CLIC timer interrupt delivery on this hart.
///
/// # Safety
/// The caller must own the timer source and have installed its trap handler.
#[cfg(feature = "esp32p4-clic")]
pub unsafe fn set_irq_enabled(enabled: bool) {
    let allowed = P4_CLIC_TIMER_ALLOWED.load(core::sync::atomic::Ordering::Acquire);
    p4_clic_write_enable(enabled && allowed);
}

/// Allows the P4 CLIC timer interrupt to be unmasked.
///
/// The runtime calls this only after its timer IRQ handler is registered.
#[cfg(feature = "esp32p4-clic")]
pub fn allow_boot_timer_irq() {
    P4_CLIC_TIMER_ALLOWED.store(true, core::sync::atomic::Ordering::Release);
    p4_clic_write_enable(true);
}
