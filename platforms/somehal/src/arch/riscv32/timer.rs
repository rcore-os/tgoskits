//! ESP32-S31 has one SBI TIME comparator, owned by the boot hart.
//! Each CPU still owns its scheduler clock event. CPU 1 asks CPU 0 to
//! reprogram the comparator and receives a separate, level-triggered IRQ
//! when its own absolute deadline expires.

use ax_sync::RawSpinLock;
use someboot::{SystimerArch, arch::Arch};

use super::clic;
pub use crate::boot_timer::{
    CounterStability, ack, duration_to_ticks, elapsed, freq, requires_irq_quiesce,
    scheduler_clock_stability, since_boot, ticks, ticks_to_duration, ticks64,
};

pub(super) const REMOTE_TICK: usize = 17;
pub(super) const REPROGRAM: usize = 18;
const TICK_SLOT: usize = 2;
const REPROGRAM_SLOT: usize = 3;

// Both CPUs publish under this IRQ-safe lock. Never hold it while invoking
// firmware, a scheduler callback, or a cross-CPU notification. Only CPU 0
// consumes deadlines and writes the comparator with local IRQs masked.
static DEADLINES: RawSpinLock<[Option<u64>; 2]> = RawSpinLock::new([None; 2]);

pub(super) fn init(cpu: usize, hart: usize) {
    let (slot, input) = if cpu == 0 {
        (REPROGRAM_SLOT, REPROGRAM)
    } else {
        (TICK_SLOT, REMOTE_TICK)
    };
    clic::set_doorbell(slot, false);
    clic::route(clic::CPU_DOORBELL_SOURCE + slot, input, hart);
    clic::set_enabled(input, true);
}

/// Initialize this hart before scheduler clock events are published.
pub fn enable() {
    if crate::cpu::current_cpu_idx() == Some(0) {
        Arch::systimer_enable();
    }
}

/// Only the boot CPU receives a hardware timer interrupt.
pub fn irq_enable() {
    if crate::cpu::current_cpu_idx() == Some(0) {
        Arch::systimer_irq_enable();
    }
}

fn program(deadline: Option<u64>) {
    match deadline {
        Some(ticks) => Arch::systimer_resume_oneshot(ticks),
        None => Arch::systimer_cancel_oneshot(),
    }
}

fn update(deadline: Option<u64>) {
    assert!(!ax_cpu::interrupt::irqs_enabled());
    let cpu = crate::cpu::current_cpu_idx().expect("clock event needs a bound CPU");
    let next = {
        let mut deadlines = DEADLINES.lock_irqsave();
        deadlines[cpu] = deadline;
        deadlines.iter().flatten().copied().min()
    };
    if cpu == 0 {
        program(next);
    } else {
        clic::set_doorbell(REPROGRAM_SLOT, true);
    }
}

/// Arm this CPU's next absolute clock event.
pub fn set_next_event_at_ticks(deadline: u64) {
    update(Some(deadline));
}

/// Resume a stopped event without disturbing a peer's pending timer.
pub fn resume_oneshot_at_ticks(deadline: u64) {
    update(Some(deadline));
}

/// Withdraw only this CPU's deadline.
pub fn cancel_oneshot() {
    update(None);
}

/// Acknowledge before observing the deadlines. A concurrent update is
/// either visible to this pass or leaves a fresh doorbell for another pass.
pub(super) fn claim(input: usize) -> bool {
    if input == REMOTE_TICK {
        clic::set_doorbell(TICK_SLOT, false);
        return true;
    }
    if input == REPROGRAM {
        clic::set_doorbell(REPROGRAM_SLOT, false);
    }
    let now = ticks64();
    let (local, remote, next) = {
        let mut deadlines = DEADLINES.lock_irqsave();
        let local = deadlines[0].take_if(|t| *t <= now).is_some();
        let remote = deadlines[1].take_if(|t| *t <= now).is_some();
        (local, remote, deadlines.iter().flatten().copied().min())
    };
    program(next);
    if remote {
        clic::set_doorbell(TICK_SLOT, true);
    }
    local
}
