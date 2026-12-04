//! SYSTIMER unit 0 routed to a non-vectored CLIC input on hart 0.

use core::sync::atomic::{AtomicU32, Ordering};

use mmio_api::MmioRaw;

use super::{Peripherals, counter};

const SYSTIMER: usize = 0x2039_9000;
const UNIT: u32 = 1 << 30;
const ALARM: u32 = 1 << 24;
const CHECKPOINT: u32 = 1 << 23;
const NO_DEFERRED_ALARM: u32 = u32::MAX;
static HALF_EPOCH: AtomicU32 = AtomicU32::new(0);
// Target 0 retains the low 52 bits in hardware while disabled.
static DEFERRED_EPOCH: AtomicU32 = AtomicU32::new(NO_DEFERRED_ALARM);
/// External CLIC input routed to SYSTIMER target zero.
pub const VECTOR: usize = 17;
/// Private hart-zero interrupt for counter epoch maintenance (SYSTIMER_TARGET1).
pub const CHECKPOINT_VECTOR: usize = 18;

impl Peripherals {
    /// Initializes the counter and routes its masked alarm to hart zero.
    pub fn enable_timer(&self) {
        let clock = (self.registers)(0x2058_7000, 0x400);
        clock.write(0x120, 3u32);
        clock.write(0x120, 0x11u32);
        let timer = (self.registers)(SYSTIMER, 0x100);
        timer.write(0, UNIT);
        timer.write(0x34, 0u32);
        timer.write(0x38, 0u32);
        timer.write(0x6c, 3u32);
        timer.write(0x64, 3u32);
        let now = self.ticks();
        HALF_EPOCH.store((now / counter::HALF) as u32, Ordering::Release);
        rearm_checkpoint(&timer, now);
        // Matrix source 33 is SYSTIMER_TARGET0. Route to external CLIC line 1.
        let matrix = (self.registers)(0x2058_5000, 0x800);
        matrix.write(33 * 4, VECTOR as u32);
        matrix.write(34 * 4, CHECKPOINT_VECTOR as u32);
        let clic = (self.registers)(0x1080_0000, 0x1100);
        // Three level bits, non-vectored, active-high level, initially masked.
        clic.write(0, 6u32);
        clic.write(0x1000 + 4 * VECTOR, 0x80c0_0000u32);
        clic.write(0x1000 + 4 * CHECKPOINT_VECTOR, 0x80c0_0100u32);
        // SAFETY: Only hart 0 owns this machine interrupt threshold.
        unsafe { core::arch::asm!("csrw 0x347, zero", options(nostack)) };
    }

    /// Takes an atomic snapshot of the complete counter.
    pub fn ticks(&self) -> u64 {
        let timer = (self.registers)(SYSTIMER, 0x100);
        loop {
            let epoch = HALF_EPOCH.load(Ordering::Acquire);
            let raw = snapshot(&timer);
            if HALF_EPOCH.load(Ordering::Acquire) == epoch {
                return counter::extend(epoch, raw);
            }
        }
    }

    /// Advances the software epoch independently of target zero's IRQ mask.
    pub fn handle_timer_checkpoint(&self) {
        riscv::interrupt::machine::free(|| {
            let t = (self.registers)(SYSTIMER, 0x100);
            let now = self.ticks();
            HALF_EPOCH.store((now / counter::HALF) as u32, Ordering::Release);
            rearm_checkpoint(&t, now);
            let epoch = DEFERRED_EPOCH.load(Ordering::Relaxed);
            if epoch != NO_DEFERRED_ALARM {
                let low = (u64::from(t.read::<u32>(0x1c)) << 32) | u64::from(t.read::<u32>(0x20));
                program_event(&t, now, (u64::from(epoch) << 52) | low);
            }
        });
    }

    /// Programs an absolute one-shot deadline in the peripheral counter domain.
    pub fn set_next_event_at_ticks(&self, deadline: u64) {
        riscv::interrupt::machine::free(|| {
            let t = (self.registers)(SYSTIMER, 0x100);
            program_event(&t, self.ticks(), deadline);
        });
    }

    /// Disarms the scheduler comparator; the independent epoch alarm stays active.
    pub fn cancel_oneshot(&self) {
        riscv::interrupt::machine::free(|| {
            let t = (self.registers)(SYSTIMER, 0x100);
            t.write(0, UNIT | CHECKPOINT);
            t.write(0x6c, 1u32);
            DEFERRED_EPOCH.store(NO_DEFERRED_ALARM, Ordering::Relaxed);
        });
    }

    /// Masks or unmasks the CLIC input without stopping the counter.
    pub fn set_irq_enabled(&self, enabled: bool) {
        (self.registers)(0x1080_1000, 0x100).write(VECTOR * 4 + 1, u8::from(enabled));
    }
}

fn snapshot(timer: &MmioRaw) -> u64 {
    timer.write(4, 1u32 << 30);
    while timer.read::<u32>(4) & (1 << 29) == 0 {
        core::hint::spin_loop();
    }

    // Another reader can refresh the latch between the two MMIO reads.
    // ESP-IDF rechecks the low word before accepting the sampled high word.
    let mut low = timer.read::<u32>(0x44);
    loop {
        let high = timer.read::<u32>(0x40);
        let next_low = timer.read::<u32>(0x44);
        if low == next_low {
            return (u64::from(high) << 32) | u64::from(low);
        }
        low = next_low;
    }
}

// Target 1 wakes hart zero well within the 52-bit counter's half range.
fn rearm_checkpoint(t: &MmioRaw, now: u64) {
    let conf = t.read::<u32>(0);
    t.write(0, conf & !CHECKPOINT);
    t.write(0x6c, 2u32);
    let next = now.wrapping_add(counter::HALF / 2) & counter::MASK;
    t.write(0x24, (next >> 32) as u32);
    t.write(0x28, next as u32);
    t.write(0x54, 1u32);
    t.write(0, conf | CHECKPOINT);
}

// Target registers and DEFERRED_EPOCH belong to hart zero with IRQs masked.
fn program_event(t: &MmioRaw, now: u64, deadline: u64) {
    let (raw, arm) = counter::target(now, deadline);
    t.write(0, UNIT | CHECKPOINT);
    t.write(0x6c, 1u32);
    t.write(0x1c, (raw >> 32) as u32);
    t.write(0x20, raw as u32);
    t.write(0x50, 1u32);
    if arm {
        DEFERRED_EPOCH.store(NO_DEFERRED_ALARM, Ordering::Relaxed);
        t.write(0, UNIT | CHECKPOINT | ALARM);
    } else {
        DEFERRED_EPOCH.store((deadline / counter::MODULUS) as u32, Ordering::Relaxed);
    }
}

/// Counter frequency in Hz after the fixed crystal divider.
pub const fn freq() -> usize {
    16_000_000
}

/// Converts the fixed 16 MHz counter to whole nanoseconds, saturating on overflow.
pub const fn ticks_to_nanos(ticks: u64) -> u64 {
    // Two ticks are exactly 125 ns. Divide first to preserve the full input range.
    const TWO_TICKS_NS: u64 = 2_000_000_000 / freq() as u64;
    (ticks / 2)
        .saturating_mul(TWO_TICKS_NS)
        .saturating_add((ticks % 2) * (TWO_TICKS_NS / 2))
}
