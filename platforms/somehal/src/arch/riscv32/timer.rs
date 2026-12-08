//! Boot-selected single-hart system timer.
pub use esp32s31_peripherals::timer::{CHECKPOINT_VECTOR, VECTOR, freq, ticks_to_nanos};

use super::SOC;

pub fn enable() {
    SOC.enable_timer();
}
pub fn handle_checkpoint() {
    SOC.handle_timer_checkpoint();
}
pub fn ticks() -> u64 {
    SOC.ticks()
}
pub fn set_next_event_at_ticks(deadline: u64) {
    SOC.set_next_event_at_ticks(deadline);
}
pub use set_next_event_at_ticks as resume_oneshot_at_ticks;
pub const fn requires_irq_quiesce() -> bool {
    true
}
pub fn cancel_oneshot() {
    SOC.cancel_oneshot();
}
pub fn set_irq_enabled(enabled: bool) {
    SOC.set_irq_enabled(enabled);
}
