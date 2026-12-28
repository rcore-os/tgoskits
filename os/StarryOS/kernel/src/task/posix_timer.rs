//! POSIX per-process interval timers (timer_create, timer_settime, etc.)

#[cfg(axtest)]
use alloc::sync::Weak;
use alloc::{collections::BTreeMap, sync::Arc};
use core::{
    mem,
    ops::Bound::{Excluded, Included, Unbounded},
    sync::atomic::{AtomicBool, AtomicI32, Ordering},
    time::Duration,
};

use ax_runtime::hal::time::{NANOS_PER_SEC, monotonic_time_nanos, wall_time};
use linux_raw_sys::general::{
    CLOCK_BOOTTIME, CLOCK_MONOTONIC, CLOCK_MONOTONIC_COARSE, CLOCK_MONOTONIC_RAW,
    CLOCK_PROCESS_CPUTIME_ID, CLOCK_REALTIME, CLOCK_REALTIME_COARSE, CLOCK_THREAD_CPUTIME_ID,
    SIGEV_NONE, SIGEV_SIGNAL, SIGEV_THREAD, SIGEV_THREAD_ID,
};
use starry_signal::{SignalInfo, Signo};

use super::{
    PidIdentity,
    timer::{AlarmChange, AlarmSlot, AlarmTarget, AlarmToken},
};
use crate::{StarryError, StarryResult, sync::Mutex, time::ClockDeadline};

const EXPIRY_SCAN_BATCH_SIZE: usize = 16;
const MAX_TIMER_NANOS: u64 = i64::MAX as u64;

#[cfg(axtest)]
fn test_alarm_target() -> AlarmTarget {
    AlarmTarget::Process(Weak::<PidIdentity>::new())
}

#[derive(Clone, Copy)]
struct TimerClockSnapshot {
    realtime: u64,
    monotonic: u64,
    boottime: u64,
}

impl TimerClockSnapshot {
    fn capture(mut now_ns: impl FnMut(u32) -> u64) -> Self {
        Self {
            realtime: now_ns(CLOCK_REALTIME),
            monotonic: now_ns(CLOCK_MONOTONIC),
            boottime: now_ns(CLOCK_BOOTTIME),
        }
    }

    fn now(self, clock_id: u32) -> u64 {
        match clock_id {
            CLOCK_REALTIME => self.realtime,
            CLOCK_MONOTONIC => self.monotonic,
            CLOCK_BOOTTIME => self.boottime,
            _ => unreachable!("unsupported POSIX timer clock"),
        }
    }
}

struct ExpiryOutcome {
    timer_id: i32,
    signal: Option<SignalInfo>,
    thread_target: Option<Arc<PidIdentity>>,
    alarm_change: AlarmChange,
}

impl ExpiryOutcome {
    fn apply(
        self,
        table: &PosixTimerTable,
        target: AlarmTarget,
        emitter: &mut impl FnMut(SignalInfo),
    ) {
        // settime/delete/exec invalidate the slot generation before updating
        // the alarm queue. Mirror Linux's it_signal_seq check at the signal
        // publication boundary so an expiry collected by an older generation
        // cannot publish after the timer was replaced.
        if self.alarm_change.is_current_generation()
            && let Some(signal) = self.signal
        {
            if let Some(identity) = self.thread_target {
                if let Some(task) = identity.live_task() {
                    if !matches!(
                        super::send_signal_to_task(&task, None, Some(signal)),
                        Ok(true)
                    ) && let AlarmChange::Schedule { token, .. } = &self.alarm_change
                    {
                        table.stop_thread_alarm(self.timer_id, token);
                        return;
                    }
                } else if let AlarmChange::Schedule { token, .. } = &self.alarm_change {
                    table.stop_thread_alarm(self.timer_id, token);
                    return;
                }
            } else {
                emitter(signal);
            }
        }
        self.alarm_change.apply(target);
    }
}

struct ExpiryScanBatch {
    outcomes: heapless::Vec<ExpiryOutcome, EXPIRY_SCAN_BATCH_SIZE>,
    last_scanned_id: Option<i32>,
    complete: bool,
}

impl ExpiryScanBatch {
    const fn new() -> Self {
        Self {
            outcomes: heapless::Vec::new(),
            last_scanned_id: None,
            complete: false,
        }
    }

    fn push(&mut self, outcome: ExpiryOutcome) {
        if self.outcomes.push(outcome).is_err() {
            unreachable!("expiry scan produced more than one outcome per timer")
        }
    }

    fn apply(
        self,
        table: &PosixTimerTable,
        target: AlarmTarget,
        emitter: &mut impl FnMut(SignalInfo),
    ) {
        for outcome in self.outcomes {
            outcome.apply(table, target.clone(), emitter);
        }
    }
}

/// Kernel-side representation of a POSIX timer.
struct PosixTimer {
    /// The clock used by this timer.
    clock_id: u32,
    /// Signal to deliver on expiry (None for SIGEV_NONE).
    signo: Option<Signo>,
    /// Stable target generation for SIGEV_THREAD_ID, retained until deletion.
    thread_target: Option<Arc<PidIdentity>>,
    /// The sigev_value passed by the user at timer_create time.
    /// Delivered back in siginfo_t.si_value on expiry.
    sigev_value: i64,
    /// Interval for periodic timers (0 = one-shot).
    interval_ns: u64,
    /// Relative realtime timers run on the monotonic clock.
    deadline_clock_id: u32,
    /// Absolute deadline in `deadline_clock_id`'s domain, or 0 if disarmed.
    deadline_ns: u64,
    /// Stable alarm-queue identity with generation-based stale-wakeup rejection.
    alarm_slot: AlarmSlot,
}

impl PosixTimer {
    fn alarm_deadline(&self) -> ClockDeadline {
        let deadline = Duration::from_nanos(self.deadline_ns);
        if self.deadline_clock_id == CLOCK_REALTIME {
            ClockDeadline::Realtime(deadline)
        } else {
            ClockDeadline::Monotonic(deadline)
        }
    }

    fn remaining_ns(&self, clocks: TimerClockSnapshot) -> u64 {
        let now = clocks.now(self.deadline_clock_id);
        // Linux common_timer_get() advances a pending periodic timer on
        // demand, even when its target exited and no alarm will wake us.
        if self.thread_target.is_some()
            && self.deadline_ns != 0
            && now >= self.deadline_ns
            && let Some(elapsed) = (now - self.deadline_ns).checked_rem(self.interval_ns)
        {
            return self.interval_ns - elapsed;
        }
        self.deadline_ns.saturating_sub(now)
    }

    fn poll_expiry(
        &mut self,
        timer_id: i32,
        now: u64,
        trigger: Option<&AlarmToken>,
    ) -> Option<ExpiryOutcome> {
        if trigger.is_some_and(|token| !self.alarm_slot.matches(token))
            || !self.alarm_slot.is_armed()
        {
            return None;
        }

        if now >= self.deadline_ns {
            let elapsed = now.saturating_sub(self.deadline_ns);
            let overrun = elapsed
                .checked_div(self.interval_ns)
                .unwrap_or(0)
                .min(i32::MAX as u64) as i32;
            let signal = self
                .signo
                .map(|signo| SignalInfo::new_timer(signo, self.sigev_value, overrun));
            let alarm_change = if let Some(elapsed_periods) = elapsed.checked_div(self.interval_ns)
            {
                // Advance to the first future period. A delayed worker
                // produces one coalesced signal rather than an unbounded
                // burst of immediate re-firings.
                let periods = elapsed_periods.saturating_add(1);
                self.deadline_ns = self
                    .deadline_ns
                    .saturating_add(periods.saturating_mul(self.interval_ns))
                    .min(MAX_TIMER_NANOS);
                self.alarm_slot.replace(Some(self.alarm_deadline()))
            } else {
                self.deadline_ns = 0;
                self.alarm_slot.replace(None)
            };
            return Some(ExpiryOutcome {
                timer_id,
                signal,
                thread_target: self.thread_target.clone(),
                alarm_change,
            });
        }

        trigger.map(|_| {
            // The physical alarm may precede a non-monotonic clock deadline.
            // Its queue entry was consumed, so publish the remaining interval
            // again.
            ExpiryOutcome {
                timer_id,
                signal: None,
                thread_target: None,
                alarm_change: self.alarm_slot.replace(Some(self.alarm_deadline())),
            }
        })
    }
}

/// The value/interval pair passed to `timer_settime`.
pub struct TimerSpec {
    pub value_sec: i64,
    pub value_nsec: i64,
    pub interval_sec: i64,
    pub interval_nsec: i64,
}

/// Notification parameters copied from userspace and an already-resolved target.
pub struct TimerEvent {
    pub notify: u32,
    pub signo: i32,
    pub value: i64,
    pub thread_target: Option<Arc<PidIdentity>>,
}

/// Per-process POSIX timer table.
pub struct PosixTimerTable {
    next_id: AtomicI32,
    armed: AtomicBool,
    timers: Mutex<BTreeMap<i32, PosixTimer>>,
}

impl Default for PosixTimerTable {
    fn default() -> Self {
        Self {
            next_id: AtomicI32::new(0),
            armed: AtomicBool::new(false),
            timers: Mutex::new(BTreeMap::new()),
        }
    }
}

/// Returns true if the clock is valid for use with POSIX timers (timer_create).
/// Linux returns EOPNOTSUPP for RAW/COARSE clocks.
fn is_supported_timer_clock(clock_id: u32) -> bool {
    matches!(clock_id, CLOCK_REALTIME | CLOCK_MONOTONIC | CLOCK_BOOTTIME)
}

/// Returns true if the clock is known by the system at all.
fn is_valid_clock(clock_id: u32) -> bool {
    matches!(
        clock_id,
        CLOCK_REALTIME
            | CLOCK_REALTIME_COARSE
            | CLOCK_MONOTONIC
            | CLOCK_MONOTONIC_RAW
            | CLOCK_MONOTONIC_COARSE
            | CLOCK_BOOTTIME
            | CLOCK_PROCESS_CPUTIME_ID
            | CLOCK_THREAD_CPUTIME_ID
    )
}

/// Validates the clock before resolving notification targets, as Linux does.
pub(crate) fn validate_timer_clock(clock_id: u32) -> StarryResult<()> {
    if is_supported_timer_clock(clock_id) {
        Ok(())
    } else if is_valid_clock(clock_id) {
        Err(StarryError::OperationNotSupported)
    } else {
        Err(StarryError::InvalidInput)
    }
}

fn clock_now_ns(clock_id: u32) -> u64 {
    match clock_id {
        CLOCK_REALTIME | CLOCK_REALTIME_COARSE => {
            let t = wall_time();
            t.as_secs()
                .saturating_mul(NANOS_PER_SEC)
                .saturating_add(t.subsec_nanos() as u64)
        }
        _ => monotonic_time_nanos() as u64,
    }
}

fn timespec_to_nanos_saturated(seconds: i64, nanoseconds: i64) -> u64 {
    (seconds as u64)
        .saturating_mul(NANOS_PER_SEC)
        .saturating_add(nanoseconds as u64)
        .min(MAX_TIMER_NANOS)
}

impl PosixTimerTable {
    fn publish_armed_state(&self, timers: &BTreeMap<i32, PosixTimer>) {
        self.armed.store(
            timers.values().any(|timer| timer.alarm_slot.is_armed()),
            Ordering::Release,
        );
    }

    // Target lookup happens outside the table lock. A concurrent settime,
    // delete or exec may already have replaced the collected generation.
    fn stop_thread_alarm(&self, id: i32, token: &AlarmToken) {
        let cancellation = {
            let timers = self.timers.lock();
            let Some(timer) = timers.get(&id) else { return };
            if !timer.alarm_slot.matches(token) {
                return;
            }
            let cancellation = timer.alarm_slot.replace(None);
            self.publish_armed_state(&timers);
            cancellation
        };
        cancellation.apply_cancellation();
    }

    /// Returns whether an expiry scan can observe an armed timer.
    pub fn has_armed_timers(&self) -> bool {
        self.armed.load(Ordering::Acquire)
    }

    /// Create a new POSIX timer. Returns the timer ID.
    pub fn create(&self, clock_id: u32, event: TimerEvent) -> StarryResult<i32> {
        validate_timer_clock(clock_id)?;
        let TimerEvent {
            notify: sigev_notify,
            signo: sigev_signo,
            value: sigev_value,
            thread_target,
        } = event;

        let signo = match sigev_notify {
            SIGEV_NONE => None,
            SIGEV_SIGNAL | SIGEV_THREAD | SIGEV_THREAD_ID => {
                if sigev_notify == SIGEV_THREAD_ID && thread_target.is_none() {
                    return Err(StarryError::InvalidInput);
                }
                if sigev_signo <= 0 || sigev_signo > 64 {
                    return Err(StarryError::InvalidInput);
                }
                Signo::from_repr(sigev_signo as u8)
            }
            _ => return Err(StarryError::InvalidInput),
        };

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let timer = PosixTimer {
            clock_id,
            signo,
            thread_target,
            sigev_value,
            interval_ns: 0,
            deadline_clock_id: clock_id,
            deadline_ns: 0,
            alarm_slot: AlarmSlot::new(),
        };
        self.timers.lock().insert(id, timer);
        Ok(id)
    }

    /// Delete a timer. Returns true if it existed.
    pub fn delete(&self, id: i32) -> bool {
        let timer = {
            let mut timers = self.timers.lock();
            let timer = timers.remove(&id);
            self.publish_armed_state(&timers);
            timer
        };
        if let Some(timer) = timer {
            let cancellation = timer.alarm_slot.replace(None);
            cancellation.apply_cancellation();
            true
        } else {
            false
        }
    }

    /// Clear all timers. Used on execve.
    pub fn clear(&self) {
        let timers = {
            let mut timers = self.timers.lock();
            let removed = mem::take(&mut *timers);
            self.armed.store(false, Ordering::Release);
            removed
        };
        for timer in timers.into_values() {
            let cancellation = timer.alarm_slot.replace(None);
            cancellation.apply_cancellation();
        }
    }

    /// Set (arm/disarm) a timer. Returns the old (interval, remaining) in nanos.
    pub fn settime(
        &self,
        target: AlarmTarget,
        id: i32,
        flags: i32,
        spec: TimerSpec,
    ) -> Result<(u64, u64), ()> {
        let TimerSpec {
            value_sec,
            value_nsec,
            interval_sec,
            interval_nsec,
        } = spec;
        // Validate timespec values
        if value_nsec < 0 || value_nsec >= NANOS_PER_SEC as i64 {
            return Err(());
        }
        if interval_nsec < 0 || interval_nsec >= NANOS_PER_SEC as i64 {
            return Err(());
        }
        if value_sec < 0 {
            return Err(());
        }
        if interval_sec < 0 {
            return Err(());
        }
        let clocks = TimerClockSnapshot::capture(clock_now_ns);

        let (old, alarm_change) = {
            let mut timers = self.timers.lock();
            let timer = timers.get_mut(&id).ok_or(())?;

            // Compute old remaining time
            let old_interval = timer.interval_ns;
            let old_remaining = timer.remaining_ns(clocks);

            // Compute new values
            let new_value_ns = timespec_to_nanos_saturated(value_sec, value_nsec);
            let new_interval_ns = timespec_to_nanos_saturated(interval_sec, interval_nsec);

            timer.interval_ns = new_interval_ns;

            let deadline = if new_value_ns == 0 {
                timer.deadline_ns = 0;
                None
            } else {
                let absolute = flags & 1 != 0; // TIMER_ABSTIME
                timer.deadline_clock_id = if absolute {
                    timer.clock_id
                } else {
                    CLOCK_MONOTONIC
                };
                timer.deadline_ns = if absolute {
                    new_value_ns
                } else {
                    clocks
                        .now(timer.deadline_clock_id)
                        .saturating_add(new_value_ns)
                        .min(MAX_TIMER_NANOS)
                };
                Some(timer.alarm_deadline())
            };

            let alarm_change = timer.alarm_slot.replace(deadline);
            self.publish_armed_state(&timers);
            ((old_interval, old_remaining), alarm_change)
        };

        // The alarm queue is a sleeping task-context boundary. Never enter it
        // while the per-process timer metadata is locked.
        alarm_change.apply(target);

        Ok(old)
    }

    /// Get the current timer state. Returns (interval_ns, remaining_ns).
    pub fn gettime(&self, id: i32) -> Result<(u64, u64), ()> {
        let clocks = TimerClockSnapshot::capture(clock_now_ns);
        let timers = self.timers.lock();
        let timer = timers.get(&id).ok_or(())?;

        Ok((timer.interval_ns, timer.remaining_ns(clocks)))
    }

    pub(crate) fn poll_expired_for(
        &self,
        target: AlarmTarget,
        token: &AlarmToken,
        mut emitter: impl FnMut(SignalInfo),
    ) {
        if !self.has_armed_timers() {
            return;
        }
        self.poll_expired_at(target, Some(token), clock_now_ns, &mut emitter);
    }

    fn poll_expired_at(
        &self,
        target: AlarmTarget,
        trigger: Option<&AlarmToken>,
        now_ns: impl FnMut(u32) -> u64,
        mut emitter: impl FnMut(SignalInfo),
    ) {
        let clocks = TimerClockSnapshot::capture(now_ns);
        let upper_id = {
            let timers = self.timers.lock();
            timers.last_key_value().map(|(&id, _)| id)
        };
        let Some(upper_id) = upper_id else {
            return;
        };

        let mut cursor = None;
        loop {
            let batch = self.collect_expiry_batch(cursor, upper_id, trigger, clocks);
            let complete = batch.complete;
            let next_cursor = batch.last_scanned_id;
            batch.apply(self, target.clone(), &mut emitter);
            if complete {
                break;
            }
            let Some(next_cursor) = next_cursor else {
                break;
            };
            cursor = Some(next_cursor);
        }
    }

    fn collect_expiry_batch(
        &self,
        start_after: Option<i32>,
        upper_id: i32,
        trigger: Option<&AlarmToken>,
        clocks: TimerClockSnapshot,
    ) -> ExpiryScanBatch {
        let mut batch = ExpiryScanBatch::new();
        let mut timers = self.timers.lock();
        {
            let lower_bound = start_after.map_or(Unbounded, Excluded);
            let mut candidates = timers.range_mut((lower_bound, Included(upper_id)));
            for _ in 0..EXPIRY_SCAN_BATCH_SIZE {
                let Some((&id, timer)) = candidates.next() else {
                    break;
                };
                batch.last_scanned_id = Some(id);
                if let Some(outcome) =
                    timer.poll_expiry(id, clocks.now(timer.deadline_clock_id), trigger)
                {
                    batch.push(outcome);
                }
            }
            batch.complete = candidates.next().is_none();
        }
        self.publish_armed_state(&timers);
        batch
    }
}

#[cfg(all(test, not(axtest)))]
fn posix_timer_clock_validation_rules_hold_for_test() -> bool {
    use linux_raw_sys::general::{
        CLOCK_BOOTTIME, CLOCK_MONOTONIC, CLOCK_MONOTONIC_COARSE, CLOCK_MONOTONIC_RAW,
        CLOCK_PROCESS_CPUTIME_ID, CLOCK_REALTIME, CLOCK_REALTIME_COARSE, CLOCK_THREAD_CPUTIME_ID,
    };

    // is_supported_timer_clock: only REALTIME, MONOTONIC, BOOTTIME are supported for timer_create.
    let supported = is_supported_timer_clock(CLOCK_REALTIME)
        && is_supported_timer_clock(CLOCK_MONOTONIC)
        && is_supported_timer_clock(CLOCK_BOOTTIME);
    let unsupported_raw = !is_supported_timer_clock(CLOCK_MONOTONIC_RAW);
    let unsupported_coarse = !is_supported_timer_clock(CLOCK_MONOTONIC_COARSE);
    let unsupported_coarse_rt = !is_supported_timer_clock(CLOCK_REALTIME_COARSE);
    let unknown = !is_supported_timer_clock(999);

    // is_valid_clock: broader set includes RAW/COARSE/CPU-time clocks.
    let valid_known = is_valid_clock(CLOCK_REALTIME)
        && is_valid_clock(CLOCK_REALTIME_COARSE)
        && is_valid_clock(CLOCK_MONOTONIC)
        && is_valid_clock(CLOCK_MONOTONIC_RAW)
        && is_valid_clock(CLOCK_MONOTONIC_COARSE)
        && is_valid_clock(CLOCK_BOOTTIME)
        && is_valid_clock(CLOCK_PROCESS_CPUTIME_ID)
        && is_valid_clock(CLOCK_THREAD_CPUTIME_ID);
    let invalid_unknown = !is_valid_clock(999);

    supported
        && unsupported_raw
        && unsupported_coarse
        && unsupported_coarse_rt
        && unknown
        && valid_known
        && invalid_unknown
}

#[cfg(axtest)]
fn posix_timer_active_gate_rules_hold_for_test() -> bool {
    let timers = PosixTimerTable::default();
    let Ok(id) = timers.create(
        CLOCK_MONOTONIC,
        TimerEvent {
            notify: SIGEV_NONE,
            signo: 0,
            value: 0,
            thread_target: None,
        },
    ) else {
        return false;
    };
    if timers.has_armed_timers() {
        return false;
    }

    let armed = timers.settime(
        test_alarm_target(),
        id,
        0,
        TimerSpec {
            value_sec: 0,
            value_nsec: 1_000_000,
            interval_sec: 0,
            interval_nsec: 0,
        },
    );
    if armed.is_err() || !timers.has_armed_timers() {
        return false;
    }

    let disarmed = timers.settime(
        test_alarm_target(),
        id,
        0,
        TimerSpec {
            value_sec: 0,
            value_nsec: 0,
            interval_sec: 0,
            interval_nsec: 0,
        },
    );
    disarmed.is_ok() && !timers.has_armed_timers() && timers.delete(id)
}

#[cfg(axtest)]
fn test_armed_slot() -> AlarmSlot {
    let slot = AlarmSlot::new();
    // Synthetic scans consume the deadline directly, without a queue worker.
    let _ = slot.replace(Some(ClockDeadline::Monotonic(Duration::from_nanos(1))));
    slot
}

#[cfg(axtest)]
fn posix_timer_clock_sampling_rules_hold_for_test() -> bool {
    use core::cell::Cell;

    let table = PosixTimerTable::default();
    {
        let mut timers = table.timers.lock();
        timers.insert(
            1,
            PosixTimer {
                clock_id: CLOCK_MONOTONIC,
                deadline_clock_id: CLOCK_MONOTONIC,
                signo: None,
                thread_target: None,
                sigev_value: 0,
                interval_ns: 0,
                deadline_ns: 1,
                alarm_slot: test_armed_slot(),
            },
        );
        table.publish_armed_state(&timers);
    }

    let sampled_outside_metadata = Cell::new(false);
    table.poll_expired_at(
        test_alarm_target(),
        None,
        |_| {
            sampled_outside_metadata.set(table.timers.try_lock().is_some());
            2
        },
        |_| {},
    );
    sampled_outside_metadata.get()
}

#[cfg(axtest)]
fn posix_timer_saturating_timespec_rules_hold_for_test() -> bool {
    let table = PosixTimerTable::default();
    let Ok(id) = table.create(
        CLOCK_MONOTONIC,
        TimerEvent {
            notify: SIGEV_NONE,
            signo: 0,
            value: 0,
            thread_target: None,
        },
    ) else {
        return false;
    };
    if table
        .settime(
            test_alarm_target(),
            id,
            1,
            TimerSpec {
                value_sec: i64::MAX,
                value_nsec: (NANOS_PER_SEC - 1) as i64,
                interval_sec: i64::MAX,
                interval_nsec: (NANOS_PER_SEC - 1) as i64,
            },
        )
        .is_err()
    {
        return false;
    }

    let timers = table.timers.lock();
    let Some(timer) = timers.get(&id) else {
        return false;
    };
    timer.deadline_ns == i64::MAX as u64 && timer.interval_ns == i64::MAX as u64
}

#[cfg(axtest)]
fn posix_timer_expiry_batch_rules_hold_for_test() -> bool {
    use core::cell::Cell;

    let table = PosixTimerTable::default();
    {
        let mut timers = table.timers.lock();
        for id in 0..=(EXPIRY_SCAN_BATCH_SIZE as i32) {
            timers.insert(
                id,
                PosixTimer {
                    clock_id: CLOCK_MONOTONIC,
                    deadline_clock_id: CLOCK_MONOTONIC,
                    signo: Some(Signo::SIGALRM),
                    thread_target: None,
                    sigev_value: id as i64,
                    interval_ns: 0,
                    deadline_ns: 1,
                    alarm_slot: test_armed_slot(),
                },
            );
        }
        table.publish_armed_state(&timers);
    }

    let emitted = Cell::new(0);
    let callbacks_outside_metadata = Cell::new(true);
    table.poll_expired_at(
        test_alarm_target(),
        None,
        |_| 2,
        |_| {
            callbacks_outside_metadata
                .set(callbacks_outside_metadata.get() && table.timers.try_lock().is_some());
            emitted.set(emitted.get() + 1);
        },
    );
    emitted.get() == EXPIRY_SCAN_BATCH_SIZE + 1
        && callbacks_outside_metadata.get()
        && !table.has_armed_timers()
}

#[cfg(axtest)]
fn posix_timer_stale_expiry_signal_is_suppressed_for_test() -> bool {
    use core::cell::Cell;

    let table = PosixTimerTable::default();
    {
        let mut timers = table.timers.lock();
        timers.insert(
            1,
            PosixTimer {
                clock_id: CLOCK_MONOTONIC,
                deadline_clock_id: CLOCK_MONOTONIC,
                signo: Some(Signo::SIGALRM),
                thread_target: None,
                sigev_value: 7,
                interval_ns: 0,
                deadline_ns: 1,
                alarm_slot: test_armed_slot(),
            },
        );
        table.publish_armed_state(&timers);
    }

    let batch = table.collect_expiry_batch(
        None,
        1,
        None,
        TimerClockSnapshot {
            realtime: 2,
            monotonic: 2,
            boottime: 2,
        },
    );
    if batch.outcomes.len() != 1 {
        return false;
    }
    if table
        .settime(
            test_alarm_target(),
            1,
            0,
            TimerSpec {
                value_sec: 0,
                value_nsec: 0,
                interval_sec: 0,
                interval_nsec: 0,
            },
        )
        .is_err()
    {
        return false;
    }

    let emitted = Cell::new(0);
    batch.apply(&table, test_alarm_target(), &mut |_| {
        emitted.set(emitted.get() + 1)
    });
    emitted.get() == 0
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::{
        EXPIRY_SCAN_BATCH_SIZE, ExpiryOutcome, ExpiryScanBatch,
        posix_timer_clock_validation_rules_hold_for_test,
    };

    #[test]
    fn posix_timer_clock_validation_rules_hold() {
        assert!(posix_timer_clock_validation_rules_hold_for_test());
    }

    #[test]
    fn expiry_scan_uses_a_fixed_capacity_batch() {
        let batch = ExpiryScanBatch::new();
        let _: &heapless::Vec<ExpiryOutcome, { EXPIRY_SCAN_BATCH_SIZE }> = &batch.outcomes;
    }
}

#[cfg(all(test, axtest))]
mod axtests {
    #[axtest::axtest]
    fn posix_timer_active_gate_rules_hold() {
        assert!(super::posix_timer_active_gate_rules_hold_for_test());
    }

    #[axtest::axtest]
    fn posix_timer_clock_sampling_rules_hold() {
        assert!(super::posix_timer_clock_sampling_rules_hold_for_test());
    }

    #[axtest::axtest]
    fn posix_timer_saturating_timespec_rules_hold() {
        assert!(super::posix_timer_saturating_timespec_rules_hold_for_test());
    }

    #[axtest::axtest]
    fn posix_timer_expiry_batch_rules_hold() {
        assert!(super::posix_timer_expiry_batch_rules_hold_for_test());
    }

    #[axtest::axtest]
    fn periodic_timer_stops_waking_after_target_exit() {
        use super::*;
        use crate::task::{
            new_test_pid_namespace, new_test_process_identity, new_test_thread_identity,
        };

        let namespace = new_test_pid_namespace();
        let (process, _tgid) = new_test_process_identity(&namespace);
        let (thread, _tid) =
            new_test_thread_identity(&namespace, &process, Arc::new(AtomicBool::new(false)));
        let table = PosixTimerTable::default();
        let id = table
            .create(
                CLOCK_MONOTONIC,
                TimerEvent {
                    notify: SIGEV_THREAD_ID,
                    signo: Signo::SIGUSR1 as i32,
                    value: 1,
                    thread_target: Some(thread.clone()),
                },
            )
            .unwrap();
        let arm = || {
            table
                .settime(
                    test_alarm_target(),
                    id,
                    0,
                    TimerSpec {
                        value_sec: 3600,
                        value_nsec: 0,
                        interval_sec: 3600,
                        interval_nsec: 0,
                    },
                )
                .unwrap()
        };
        arm();
        let (slot, deadline) = {
            let timers = table.timers.lock();
            let timer = &timers[&id];
            (timer.alarm_slot.clone(), timer.deadline_ns)
        };
        assert!(slot.is_queued_for_test());
        thread.mark_task_exited().complete();

        // Advance the scan clock while the real deadline remains far in the future.
        table.poll_expired_at(
            test_alarm_target(),
            None,
            |_| deadline,
            |_| panic!("misdirected signal"),
        );
        assert!(
            !slot.is_queued_for_test(),
            "exited thread still has a periodic alarm"
        );
        assert!(!table.has_armed_timers());

        // A concurrent settime must survive cancellation of the old expiry.
        arm();
        let old = table.collect_expiry_batch(
            None,
            id,
            None,
            TimerClockSnapshot::capture(|_| deadline * 2),
        );
        let AlarmChange::Schedule { token, .. } = &old.outcomes[0].alarm_change else {
            panic!("expected periodic expiry");
        };
        arm();
        table.stop_thread_alarm(id, token);
        assert!(table.has_armed_timers());
        assert!(slot.is_queued_for_test());
        assert!(table.delete(id));
        assert!(!slot.is_queued_for_test());
    }

    #[axtest::axtest]
    fn periodic_timer_rejects_a_target_exiting_before_pid_retirement() {
        use super::*;
        use crate::task::{
            PidReservation, PidReservationKind, ROOT_PID_NS, Tgid, Thread, Tid, UserThreadOptions,
            prepare_user_thread,
        };

        let reservation =
            PidReservation::reserve(&ROOT_PID_NS, PidReservationKind::ProcessLeader).unwrap();
        let identity = reservation.identity();
        let tid = identity.acquire_role::<Tid>().unwrap();
        let tgid = identity.acquire_role::<Tgid>().unwrap();
        let process = crate::task::new_test_process_data(identity.clone(), tgid);
        let mut blocked = starry_signal::SignalSet::default();
        blocked.add(Signo::SIGCONT);
        let thread = Thread::new(
            identity.clone(),
            tid,
            process.clone(),
            None,
            blocked,
            scope_local::Scope::new(),
        )
        .unwrap();
        let staged = prepare_user_thread(
            || panic!("staged timer target must not execute"),
            thread,
            UserThreadOptions::new("timer-exit-window").unwrap(),
        )
        .unwrap()
        .stage()
        .unwrap();
        reservation.publish().unwrap();
        staged.with_task(|task| {
            identity.attach_task(task);
            let thread = task.as_thread();
            {
                let _update = process.thread_group_update();
                assert!(thread.begin_exit());
            }
            assert!(
                identity.live_task().is_some(),
                "exercise the pre-retirement window"
            );
            let table = PosixTimerTable::default();
            let id = table
                .create(
                    CLOCK_MONOTONIC,
                    TimerEvent {
                        notify: SIGEV_THREAD_ID,
                        signo: Signo::SIGCONT as i32,
                        value: 1,
                        thread_target: Some(identity.clone()),
                    },
                )
                .unwrap();
            table
                .settime(
                    test_alarm_target(),
                    id,
                    0,
                    TimerSpec {
                        value_sec: 3600,
                        value_nsec: 0,
                        interval_sec: 3600,
                        interval_nsec: 0,
                    },
                )
                .unwrap();
            let (slot, deadline) = {
                let timers = table.timers.lock();
                let timer = &timers[&id];
                (timer.alarm_slot.clone(), timer.deadline_ns)
            };
            let generation = process.continue_generation();
            table.poll_expired_at(
                test_alarm_target(),
                None,
                |_| deadline,
                |_| panic!("thread timer became process directed"),
            );
            assert!(
                !thread.signal().pending().has(Signo::SIGCONT),
                "timer signal was queued after begin_exit"
            );
            assert_eq!(
                process.continue_generation(),
                generation,
                "rejected timer signal resumed the process"
            );
            assert!(
                !slot.is_queued_for_test(),
                "exiting target retained its periodic alarm"
            );
            assert!(!table.has_armed_timers());
            assert!(table.delete(id));
            identity.mark_task_exited().complete();
        });
        drop(staged);
    }

    #[axtest::axtest]
    fn posix_timer_stale_expiry_signal_is_suppressed() {
        assert!(super::posix_timer_stale_expiry_signal_is_suppressed_for_test());
    }
}
