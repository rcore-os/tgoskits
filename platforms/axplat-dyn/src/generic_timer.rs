//! Dynamic platform's hardware timer provider.

use ax_plat::{
    irq::IrqId,
    time::{SchedulerClockStability, TimeIf},
};

/// Architectural timer and scheduler clock.
pub struct Timer;

impl TimeIf for Timer {
    fn current_ticks() -> u64 {
        somehal::timer::ticks() as u64
    }

    fn frequency_hz() -> u64 {
        somehal::timer::freq() as u64
    }

    fn scheduler_clock_stability() -> SchedulerClockStability {
        match somehal::timer::scheduler_clock_stability() {
            somehal::timer::CounterStability::Stable => SchedulerClockStability::Stable,
            somehal::timer::CounterStability::Unstable => SchedulerClockStability::Unstable,
        }
    }

    fn irq_num() -> IrqId {
        somehal::irq::systick_irq()
    }

    fn set_oneshot_at_ticks(deadline_ticks: u64) {
        somehal::timer::set_next_event_at_ticks(deadline_ticks);
    }

    fn oneshot_timer_requires_irq_quiesce() -> bool {
        somehal::timer::requires_irq_quiesce()
    }

    fn resume_oneshot_at_ticks(deadline_ticks: u64) {
        somehal::timer::resume_oneshot_at_ticks(deadline_ticks);
    }

    fn cancel_oneshot_timer() {
        somehal::timer::cancel_oneshot();
    }
}

#[cfg(all(feature = "rtc", target_arch = "loongarch64"))]
pub(crate) fn try_init_epoch_offset_from_firmware() -> bool {
    let Some(epoch_time_nanos) = somehal::rtc::epoch_time_nanos() else {
        debug!("axplat-dyn: firmware RTC is not available");
        return false;
    };

    if axklib::time::try_init_epoch_offset(epoch_time_nanos) {
        info!("axplat-dyn: initialized wall clock from firmware RTC");
        true
    } else {
        debug!("axplat-dyn: firmware RTC skipped because epoch offset is already initialized");
        false
    }
}
