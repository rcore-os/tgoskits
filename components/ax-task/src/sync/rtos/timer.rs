//! FreeRTOS-style one-shot and auto-reload software timers backed by `ktimer`.

use alloc::{boxed::Box, sync::Arc};
use core::{
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use super::RtosError;
use crate::{
    runtime::task_runtime,
    sync::RawSpinLock,
    time::timer::{
        KernelTimerAction, KernelTimerHandle, cancel_kernel_timer,
        register_restartable_kernel_timer,
    },
};

/// Operating mode of a [`SoftwareTimer`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TimerMode {
    /// Fires once after the configured period, then becomes inactive.
    OneShot,
    /// Automatically rearms after each expiry using the configured period.
    AutoReload,
}

struct TimerState {
    active: bool,
    generation: u64,
    period: Duration,
    mode: TimerMode,
    handle: Option<KernelTimerHandle>,
}

struct SoftwareTimerInner {
    state: RawSpinLock<TimerState>,
    expiry_count: AtomicU64,
    callback: Arc<dyn Fn() + Send + Sync>,
}

/// FreeRTOS-style software timer running callbacks in the owner CPU's `ktimers/%u`
/// task context without holding timer locks during callback invocation.
pub struct SoftwareTimer {
    inner: Arc<SoftwareTimerInner>,
}

impl SoftwareTimer {
    /// Creates an inactive software timer with the given `period`, `mode`, and callback.
    ///
    /// # Errors
    ///
    /// Returns [`RtosError::InvalidArgument`] if `period` is zero.
    pub fn new(
        period: Duration,
        mode: TimerMode,
        callback: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self, RtosError> {
        if period.is_zero() {
            return Err(RtosError::InvalidArgument);
        }
        Ok(Self {
            inner: Arc::new(SoftwareTimerInner {
                state: RawSpinLock::new(TimerState {
                    active: false,
                    generation: 0,
                    period,
                    mode,
                    handle: None,
                }),
                expiry_count: AtomicU64::new(0),
                callback: Arc::new(callback),
            }),
        })
    }

    /// Starts (or restarts) the timer using its currently configured period.
    pub fn start(&self) -> Result<(), RtosError> {
        self.arm_with_period(None)
    }

    /// Resets the timer countdown from the current monotonic time.
    pub fn reset(&self) -> Result<(), RtosError> {
        self.arm_with_period(None)
    }

    /// Updates the timer period and starts/restarts the timer immediately.
    pub fn change_period(&self, new_period: Duration) -> Result<(), RtosError> {
        if new_period.is_zero() {
            return Err(RtosError::InvalidArgument);
        }
        self.arm_with_period(Some(new_period))
    }

    /// Stops the timer if active.
    pub fn stop(&self) -> Result<(), RtosError> {
        let old_handle = {
            let mut state = self.inner.state.lock_irqsave();
            state.active = false;
            state.generation = state.generation.wrapping_add(1);
            state.handle.take()
        };
        if let Some(handle) = old_handle {
            let _ = cancel_kernel_timer(handle)?;
        }
        Ok(())
    }

    /// Reports whether the timer is currently armed.
    pub fn is_active(&self) -> bool {
        self.inner.state.lock_irqsave().active
    }

    /// Returns the configured period of the timer.
    pub fn period(&self) -> Duration {
        self.inner.state.lock_irqsave().period
    }

    /// Returns the total number of times this timer's callback has fired.
    pub fn expiry_count(&self) -> u64 {
        self.inner.expiry_count.load(Ordering::Acquire)
    }

    fn arm_with_period(&self, new_period: Option<Duration>) -> Result<(), RtosError> {
        let (old_handle, generation, period) = {
            let mut state = self.inner.state.lock_irqsave();
            if let Some(p) = new_period {
                state.period = p;
            }
            let old = state.handle.take();
            state.generation = state.generation.wrapping_add(1);
            state.active = true;
            (old, state.generation, state.period)
        };
        if let Some(handle) = old_handle {
            let _ = cancel_kernel_timer(handle);
        }

        let deadline = task_runtime::monotonic_now().deadline_after(period);
        let inner = Arc::clone(&self.inner);
        let handle = register_restartable_kernel_timer(
            deadline,
            Box::new(move |expired_at| {
                let callback = {
                    let state = inner.state.lock_irqsave();
                    if !state.active || state.generation != generation {
                        return KernelTimerAction::Complete;
                    }
                    Arc::clone(&inner.callback)
                };
                inner.expiry_count.fetch_add(1, Ordering::AcqRel);
                // Invoke user callback outside the timer lock so callbacks may
                // safely call `stop`, `reset`, `RtQueue::send`, or `EventGroup::set_bits`.
                callback();

                let mut state = inner.state.lock_irqsave();
                if !state.active || state.generation != generation {
                    return KernelTimerAction::Complete;
                }
                match state.mode {
                    TimerMode::OneShot => {
                        state.active = false;
                        state.handle = None;
                        KernelTimerAction::Complete
                    }
                    TimerMode::AutoReload => {
                        let next_deadline = expired_at.deadline_after(state.period);
                        KernelTimerAction::Rearm(next_deadline)
                    }
                }
            }),
        )?;

        let mut state = self.inner.state.lock_irqsave();
        if state.generation == generation && state.active {
            state.handle = Some(handle);
        } else {
            drop(state);
            let _ = cancel_kernel_timer(handle);
        }
        Ok(())
    }
}

impl Drop for SoftwareTimer {
    fn drop(&mut self) {
        let old_handle = {
            let mut state = self.inner.state.lock_irqsave();
            state.active = false;
            state.generation = state.generation.wrapping_add(1);
            state.handle.take()
        };
        if let Some(handle) = old_handle {
            let _ = cancel_kernel_timer(handle);
        }
    }
}
