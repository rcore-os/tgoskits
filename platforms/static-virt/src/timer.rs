//! Architected non-secure physical timer on QEMU virt.

use core::arch::asm;

use arceos::platform::{
    self,
    irq::{HwIrq, IrqId},
    time::{SchedulerClockStability, TimeIf},
};

pub(super) const TIMER_LINE: u32 = 30;
struct PhysicalTimer;

#[platform::impl_plat_interface]
impl TimeIf for PhysicalTimer {
    fn current_ticks() -> u64 {
        counter()
    }

    fn frequency_hz() -> u64 {
        frequency() as u64
    }

    fn scheduler_clock_stability() -> SchedulerClockStability {
        SchedulerClockStability::Stable
    }

    fn irq_num() -> IrqId {
        IrqId::new(super::board::GIC_DOMAIN, HwIrq(TIMER_LINE))
    }

    fn set_oneshot_at_ticks(deadline_ticks: u64) {
        control(0);
        let compare = deadline_ticks.max(counter().saturating_add(1));
        write_compare(compare);
        control(1);
    }

    fn oneshot_timer_requires_irq_quiesce() -> bool {
        true
    }

    fn resume_oneshot_at_ticks(deadline_ticks: u64) {
        Self::set_oneshot_at_ticks(deadline_ticks);
    }

    fn cancel_oneshot_timer() {
        control(0);
        write_compare(u64::MAX);
    }
}

#[cfg(target_arch = "aarch64")]
fn counter() -> u64 {
    let value: u64;
    // SAFETY: EL1 has access to the non-secure physical counter.
    unsafe { asm!("isb", "mrs {value}, cntpct_el0", value = out(reg) value, options(nostack)) };
    value
}

#[cfg(target_arch = "arm")]
fn counter() -> u64 {
    let low: u32;
    let high: u32;
    // SAFETY: the QEMU Cortex-A15 exposes the physical counter in SVC mode.
    unsafe {
        asm!(
            "isb",
            "mrrc p15, 0, {low}, {high}, c14",
            low = out(reg) low,
            high = out(reg) high,
            options(nostack),
        );
    }
    (u64::from(high) << 32) | u64::from(low)
}

#[cfg(target_arch = "aarch64")]
fn frequency() -> u32 {
    let value: u64;
    // SAFETY: this reads immutable counter configuration.
    unsafe { asm!("mrs {value}, cntfrq_el0", value = out(reg) value, options(nostack)) };
    value as u32
}

#[cfg(target_arch = "arm")]
fn frequency() -> u32 {
    let value: u32;
    // SAFETY: this reads immutable counter configuration.
    unsafe { asm!("mrc p15, 0, {value}, c14, c0, 0", value = out(reg) value, options(nostack)) };
    value
}

#[cfg(target_arch = "aarch64")]
fn write_compare(value: u64) {
    // SAFETY: this board owns the local physical timer exclusively.
    unsafe { asm!("msr cntp_cval_el0, {value}", "isb", value = in(reg) value, options(nostack)) };
}

#[cfg(target_arch = "arm")]
fn write_compare(value: u64) {
    // SAFETY: this board owns the local physical timer exclusively.
    unsafe {
        asm!(
            "mcrr p15, 2, {low}, {high}, c14",
            "isb",
            low = in(reg) value as u32,
            high = in(reg) (value >> 32) as u32,
            options(nostack),
        );
    }
}

#[cfg(target_arch = "aarch64")]
fn control(value: u64) {
    // SAFETY: this board owns the local physical timer exclusively.
    unsafe { asm!("msr cntp_ctl_el0, {value}", "isb", value = in(reg) value, options(nostack)) };
}

#[cfg(target_arch = "arm")]
fn control(value: u32) {
    // SAFETY: this board owns the local physical timer exclusively.
    unsafe {
        asm!(
            "mcr p15, 0, {value}, c14, c2, 1",
            "isb",
            value = in(reg) value,
            options(nostack),
        );
    }
}
