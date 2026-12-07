use ax_runtime::task::{
    thread::current::sleep_until,
    time::{MonotonicDeadline, MonotonicInstant},
};

use super::{Duration, Instant};

/// Whether the next planned release was in the future when sampled.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PeriodicDelayOutcome {
    /// The deadline was in the future and passed to the absolute wait.
    FutureDeadline,
    /// The deadline was already reached, so no wait was requested.
    ReachedDeadline,
}

/// Why a periodic delay could not advance its planned release.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PeriodicDelayError {
    /// The requested period is zero.
    #[error("period must be positive")]
    ZeroPeriod,
    /// The next release cannot be represented in the kernel monotonic time domain.
    #[error("next release exceeds the kernel monotonic time domain")]
    DeadlineOverflow,
}

/// Advances the current thread's planned release by one period and waits if it is in the future.
///
/// Initialize `previous_release` with [`Instant::now`]. Every valid call adds `period` to the
/// previous planned release, not to the current time. A constant period preserves the initial
/// phase even when work or scheduling takes longer than expected. Missed periods are not skipped.
///
/// The outcome describes the deadline at the time of the decision. A future deadline is passed
/// to the absolute wait and cannot return early, but the thread might not have to block if the
/// deadline passes before it parks. There is no guarantee of when the thread resumes. A reached
/// deadline (including equality) is written back without blocking or voluntarily yielding.
/// Call only from an ordinary thread context that permits blocking.
///
/// # Errors
///
/// A zero period or an unrepresentable release returns an error without changing
/// `previous_release` or waiting.
///
/// # Example
///
/// ```no_run
/// use ax_std::{
///     thread::{PeriodicDelayError, PeriodicDelayOutcome, sleep_periodic},
///     time::{Duration, Instant},
/// };
///
/// fn sample_periodically(
///     mut sample: impl FnMut(),
///     mut missed: impl FnMut(),
/// ) -> Result<(), PeriodicDelayError> {
///     let period = Duration::from_millis(20);
///     let mut release = Instant::now();
///     loop {
///         sample();
///         if sleep_periodic(&mut release, period)? == PeriodicDelayOutcome::ReachedDeadline {
///             missed();
///         }
///     }
/// }
/// ```
#[track_caller]
pub fn sleep_periodic(
    previous_release: &mut Instant,
    period: Duration,
) -> Result<PeriodicDelayOutcome, PeriodicDelayError> {
    let deadline = advance_periodic_release(previous_release, period, || {
        MonotonicInstant::from_nanos(ax_hal::time::monotonic_time_nanos())
            .expect("platform monotonic clock exceeded the signed ktime domain")
    })?;
    if let Some(deadline) = deadline {
        sleep_until(deadline);
        Ok(PeriodicDelayOutcome::FutureDeadline)
    } else {
        Ok(PeriodicDelayOutcome::ReachedDeadline)
    }
}

// Sample only after validation; return a deadline only when the caller needs to wait.
fn advance_periodic_release(
    previous_release: &mut Instant,
    period: Duration,
    sample_now: impl FnOnce() -> MonotonicInstant,
) -> Result<Option<MonotonicDeadline>, PeriodicDelayError> {
    if period.is_zero() {
        return Err(PeriodicDelayError::ZeroPeriod);
    }
    let release = previous_release
        .checked_add(period)
        .ok_or(PeriodicDelayError::DeadlineOverflow)?;
    let deadline = u64::try_from(release.0.as_nanos())
        .ok()
        .and_then(MonotonicDeadline::from_nanos)
        .ok_or(PeriodicDelayError::DeadlineOverflow)?;
    let reached = sample_now().reached(deadline);
    *previous_release = release;
    Ok((!reached).then_some(deadline))
}

#[cfg(test)]
mod tests {
    use ax_runtime::task::time::KTIME_MAX_NANOS;

    use super::*;

    fn sample(nanos: u64) -> MonotonicInstant {
        MonotonicInstant::from_nanos(nanos).unwrap()
    }

    #[test]
    fn advances_one_planned_release_at_a_time() {
        let anchor = Instant(Duration::from_nanos(100));
        let period = Duration::from_nanos(10);
        for (now, wait_until) in [(109, Some(110)), (110, None), (111, None)] {
            let mut release = anchor;
            let deadline = advance_periodic_release(&mut release, period, || sample(now)).unwrap();
            assert_eq!(
                deadline.map(MonotonicDeadline::as_nanos),
                wait_until,
                "sample={now}"
            );
            assert_eq!(release.0, Duration::from_nanos(110));
        }

        let mut release = anchor;
        for (planned, wait_until) in [(110, None), (120, None), (130, Some(130))] {
            let deadline = advance_periodic_release(&mut release, period, || sample(125)).unwrap();
            assert_eq!(deadline.map(MonotonicDeadline::as_nanos), wait_until);
            assert_eq!(release.0, Duration::from_nanos(planned));
        }
    }

    #[test]
    fn rejects_invalid_periods_without_moving_the_release() {
        use PeriodicDelayError::{DeadlineOverflow, ZeroPeriod};

        let anchor = Duration::from_nanos(100);
        let mut release = Instant(anchor);
        let not_sampled = || panic!("an invalid period must not sample the clock");
        for (period, error) in [
            (Duration::ZERO, ZeroPeriod),
            (Duration::MAX, DeadlineOverflow),
            (Duration::from_nanos(u64::MAX), DeadlineOverflow),
        ] {
            assert_eq!(
                advance_periodic_release(&mut release, period, not_sampled),
                Err(error)
            );
            assert_eq!(release.0, anchor);
        }
        let period = Duration::from_nanos(1);
        assert_eq!(
            advance_periodic_release(&mut release, period, || sample(100))
                .unwrap()
                .map(MonotonicDeadline::as_nanos),
            Some(101)
        );
        assert_eq!(release.0, anchor + period);

        let limit = Duration::from_nanos(KTIME_MAX_NANOS);
        let mut release = Instant(limit - period);
        assert_eq!(
            advance_periodic_release(&mut release, period, || sample(KTIME_MAX_NANOS)),
            Ok(None)
        );
        assert_eq!(release.0, limit);
        assert_eq!(
            advance_periodic_release(&mut release, period, not_sampled),
            Err(DeadlineOverflow)
        );
        assert_eq!(release.0, limit);
    }
}
