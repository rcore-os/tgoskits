//! Workers and synchronization used by the display and render paths.
#[cfg(any(not(test), axtest))]
mod irq;
#[cfg(any(not(test), axtest))]
mod native_wait;
#[cfg(any(not(test), axtest))]
mod scheduler;
#[cfg(any(not(test), axtest))]
pub(crate) fn relax() {
    if ax_task::thread::current::validate_blocking_context().is_ok() {
        // Relaxation is advisory; a scheduler transition may make yielding
        // unavailable after the context check without invalidating the poll.
        let _ = ax_task::thread::current::yield_current_cpu();
    } else {
        // Polling while an IRQ/preemption guard is held must not schedule.
        core::hint::spin_loop();
    }
}

/// Start the wake worker before any timer or fence can queue work.
pub fn init() -> Result<(), i32> {
    #[cfg(any(not(test), axtest))]
    native_wait::init()?;
    crate::compat::drm::display::vblank_timer::init()?;
    crate::compat::drm::runtime::workqueue::init_workqueue_executor()
        .map_err(|_| -crate::compat::drm::runtime::config::EAGAIN)
}
pub(crate) mod assert;
pub(crate) mod clock;
pub(crate) mod config;
pub(crate) mod events;
pub(crate) mod kernel_types;
pub(crate) mod kmsg_dump_types;
pub(crate) mod list;
pub(crate) mod locks;
pub(crate) mod memory;
pub(crate) mod mutex;
pub(crate) mod signal;
pub(crate) mod types;
pub(crate) mod usercopy;
pub(crate) mod wait;
pub(crate) mod worker;
pub(crate) mod workqueue;
