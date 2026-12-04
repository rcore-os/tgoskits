//! FreeRTOS-style 32-bit event group with priority-ordered wake and `FromISR` support.

use alloc::{collections::VecDeque, sync::Arc};
use core::{
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
    time::Duration,
};

use super::{FromIsrOutcome, RtosError, compute_higher_priority_woken};
use crate::{
    runtime::{lock::PreemptScope, task_runtime},
    sync::RawSpinLock,
    thread::{
        SchedulingUrgency, ThreadWakeHandle,
        current::{self, CurrentParkStart},
    },
    time::MonotonicDeadline,
};

const ISR_WAKE_BATCH: usize = 16;

/// Condition matching mode for [`EventGroup::wait_bits`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EventWaitMode {
    /// Wake when any bit in the requested mask is set.
    Any,
    /// Wake only when every bit in the requested mask is set simultaneously.
    All,
}

impl EventWaitMode {
    #[inline]
    const fn matches(self, current_bits: u32, mask: u32) -> bool {
        match self {
            Self::Any => (current_bits & mask) != 0,
            Self::All => (current_bits & mask) == mask,
        }
    }
}

struct EventWaiter {
    wake: ThreadWakeHandle,
    mask: u32,
    mode: EventWaitMode,
    clear_on_exit: bool,
    matched_bits: AtomicU32,
    satisfied: AtomicBool,
    handoff_complete: AtomicBool,
}

struct EventGroupState {
    bits: u32,
    waiters: VecDeque<Arc<EventWaiter>>,
}

/// 32-bit RTOS event flag group supporting `WaitAny` / `WaitAll`, atomic
/// `clear_on_exit`, priority-ordered wakeup, and allocation-free `set_bits_from_isr`.
pub struct EventGroup {
    state: RawSpinLock<EventGroupState>,
}

impl EventGroup {
    /// Creates a new event group with all bits initially cleared.
    pub const fn new() -> Self {
        Self::with_bits(0)
    }

    /// Creates a new event group initialized with `initial_bits`.
    pub const fn with_bits(initial_bits: u32) -> Self {
        Self {
            state: RawSpinLock::new(EventGroupState {
                bits: initial_bits,
                waiters: VecDeque::new(),
            }),
        }
    }

    /// Returns the current event bitmask. Safe in both task and IRQ contexts.
    pub fn get_bits(&self) -> u32 {
        self.state.lock_irqsave().bits
    }

    /// Clears the bits specified by `mask` and returns the value prior to clearing.
    pub fn clear_bits(&self, mask: u32) -> u32 {
        let mut state = self.state.lock_irqsave();
        let previous = state.bits;
        state.bits &= !mask;
        previous
    }

    /// Sets the bits in `bits`, waking all satisfied waiters in descending
    /// scheduling-priority order, and returns the resulting event bitmask.
    pub fn set_bits(&self, bits: u32) -> u32 {
        self.set_bits_from_isr(bits).0
    }

    /// Sets `bits` from hard IRQ or task context without allocating or sleeping.
    ///
    /// Returns `(resulting_bits, outcome)` where `outcome.higher_priority_woken`
    /// indicates whether any woken waiter outranks the interrupted context.
    pub fn set_bits_from_isr(&self, bits: u32) -> (u32, FromIsrOutcome) {
        let _preempt = PreemptScope::enter();
        let mut outcome = FromIsrOutcome::default();
        let mut published_bits = {
            let mut state = self.state.lock_irqsave();
            state.bits |= bits;
            state.bits
        };

        loop {
            let mut batch: [Option<Arc<EventWaiter>>; ISR_WAKE_BATCH] = [const { None }; ISR_WAKE_BATCH];
            let mut count = 0;
            {
                let mut state = self.state.lock_irqsave();
                while count < ISR_WAKE_BATCH {
                    let Some(waiter) = pop_highest_priority_satisfied(&mut state) else {
                        break;
                    };
                    batch[count] = Some(waiter);
                    count += 1;
                }
                published_bits = state.bits;
            }
            if count == 0 {
                break;
            }
            for slot in batch.iter().take(count) {
                if let Some(waiter) = slot {
                    outcome.woke_waiter = true;
                    if compute_higher_priority_woken(&waiter.wake) {
                        outcome.higher_priority_woken = true;
                    }
                    waiter.wake.wake();
                }
            }
            let _state = self.state.lock_irqsave();
            for slot in batch.iter_mut().take(count) {
                if let Some(waiter) = slot.take() {
                    waiter.handoff_complete.store(true, Ordering::Release);
                    // Waiter registration spins until `handoff_complete` under
                    // this same lock, so dropping here never frees in IRQ.
                    drop(waiter);
                }
            }
        }
        (published_bits, outcome)
    }

    /// Blocks until the requested `mask` matches according to `mode` or `timeout` elapses.
    ///
    /// On success, returns the event group bitmask observed at the moment the
    /// wait condition became satisfied (before `clear_on_exit` is applied).
    pub fn wait_bits(
        &self,
        mask: u32,
        mode: EventWaitMode,
        clear_on_exit: bool,
        timeout: Option<Duration>,
    ) -> Result<u32, RtosError> {
        if mask == 0 {
            return Err(RtosError::InvalidArgument);
        }
        let deadline = match timeout {
            Some(dur) if dur.is_zero() => {
                let mut state = self.state.lock_irqsave();
                if mode.matches(state.bits, mask) {
                    let observed = state.bits;
                    if clear_on_exit {
                        state.bits &= !mask;
                    }
                    return Ok(observed);
                }
                return Err(RtosError::TimedOut);
            }
            Some(dur) => Some(task_runtime::monotonic_now().deadline_after(dur)),
            None => None,
        };
        self.wait_bits_inner(mask, mode, clear_on_exit, deadline)
    }

    /// Blocks until `mask` matches according to `mode` or `deadline` is reached.
    pub fn wait_bits_until(
        &self,
        mask: u32,
        mode: EventWaitMode,
        clear_on_exit: bool,
        deadline: MonotonicDeadline,
    ) -> Result<u32, RtosError> {
        if mask == 0 {
            return Err(RtosError::InvalidArgument);
        }
        self.wait_bits_inner(mask, mode, clear_on_exit, Some(deadline))
    }

    fn wait_bits_inner(
        &self,
        mask: u32,
        mode: EventWaitMode,
        clear_on_exit: bool,
        deadline: Option<MonotonicDeadline>,
    ) -> Result<u32, RtosError> {
        current::validate_blocking_context()?;
        {
            let mut state = self.state.lock_irqsave();
            if mode.matches(state.bits, mask) {
                let observed = state.bits;
                if clear_on_exit {
                    state.bits &= !mask;
                }
                return Ok(observed);
            }
        }

        let registration = EventWaiterRegistration {
            group: self,
            waiter: Arc::new(EventWaiter {
                wake: current::current_thread_handle()?.wake_handle(),
                mask,
                mode,
                clear_on_exit,
                matched_bits: AtomicU32::new(0),
                satisfied: AtomicBool::new(false),
                handoff_complete: AtomicBool::new(false),
            }),
        };

        if let Some(observed) = self.check_or_enqueue(&registration.waiter) {
            return Ok(observed);
        }

        loop {
            let expired =
                deadline.is_some_and(|dl| task_runtime::monotonic_now().reached(dl));
            {
                let mut state = self.state.lock_irqsave();
                if registration.waiter.satisfied.load(Ordering::Acquire) {
                    if registration.waiter.handoff_complete.load(Ordering::Acquire) {
                        return Ok(registration.waiter.matched_bits.load(Ordering::Acquire));
                    }
                    drop(state);
                    core::hint::spin_loop();
                    continue;
                }
                if expired {
                    registration.remove_locked(&mut state);
                    return Err(RtosError::TimedOut);
                }
            }
            let CurrentParkStart::Prepared(mut park) = current::begin_current_park()? else {
                continue;
            };
            let satisfied = {
                let _state = self.state.lock_irqsave();
                registration.waiter.satisfied.load(Ordering::Acquire)
            };
            if satisfied {
                park.cancel()?;
                continue;
            }
            if let Some(dl) = deadline
                && let Err(error) = park.arm_deadline(dl)
            {
                park.cancel()?;
                return Err(RtosError::Task(error));
            }
            park.commit()?;
        }
    }

    fn check_or_enqueue(&self, waiter: &Arc<EventWaiter>) -> Option<u32> {
        let mut replacement = VecDeque::new();
        loop {
            let mut state = self.state.lock_irqsave();
            if waiter.mode.matches(state.bits, waiter.mask) {
                let observed = state.bits;
                if waiter.clear_on_exit {
                    state.bits &= !waiter.mask;
                }
                return Some(observed);
            }
            if state.waiters.len() < state.waiters.capacity() {
                state.waiters.push_back(Arc::clone(waiter));
                return None;
            }
            if replacement.capacity() > state.waiters.len() {
                replacement.append(&mut state.waiters);
                core::mem::swap(&mut state.waiters, &mut replacement);
                state.waiters.push_back(Arc::clone(waiter));
                return None;
            }
            let cap = state
                .waiters
                .len()
                .checked_add(1)
                .expect("event group waiter count exhausted");
            drop(state);
            replacement = VecDeque::with_capacity(cap);
        }
    }
}

impl Default for EventGroup {
    fn default() -> Self {
        Self::new()
    }
}

struct EventWaiterRegistration<'a> {
    group: &'a EventGroup,
    waiter: Arc<EventWaiter>,
}

impl EventWaiterRegistration<'_> {
    fn remove_locked(&self, state: &mut EventGroupState) {
        if let Some(index) = state
            .waiters
            .iter()
            .position(|w| Arc::ptr_eq(w, &self.waiter))
        {
            state.waiters.remove(index);
        }
    }
}

impl Drop for EventWaiterRegistration<'_> {
    fn drop(&mut self) {
        loop {
            let mut state = self.group.state.lock_irqsave();
            self.remove_locked(&mut state);
            let satisfied = self.waiter.satisfied.load(Ordering::Acquire);
            if satisfied && !self.waiter.handoff_complete.load(Ordering::Acquire) {
                drop(state);
                core::hint::spin_loop();
                continue;
            }
            break;
        }
    }
}

fn pop_highest_priority_satisfied(state: &mut EventGroupState) -> Option<Arc<EventWaiter>> {
    let mut best: Option<(usize, SchedulingUrgency)> = None;
    for (index, waiter) in state.waiters.iter().enumerate() {
        if !waiter.mode.matches(state.bits, waiter.mask) {
            continue;
        }
        let urgency = waiter.wake.waiter_urgency();
        if best.is_none_or(|(_, best_urgency)| urgency < best_urgency) {
            best = Some((index, urgency));
        }
    }
    let (best_index, _) = best?;
    let waiter = state.waiters.remove(best_index)?;
    let observed = state.bits;
    if waiter.clear_on_exit {
        state.bits &= !waiter.mask;
    }
    waiter.matched_bits.store(observed, Ordering::Release);
    waiter.satisfied.store(true, Ordering::Release);
    Some(waiter)
}
