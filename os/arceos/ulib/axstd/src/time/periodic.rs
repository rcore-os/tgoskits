use ax_runtime::task::{thread::current::sleep_until, time::MonotonicDeadline};

use super::{Duration, Instant};

/// The first monotonic clock sample relative to the planned release.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PeriodicSleepOutcome {
    /// The sample preceded the release, even if the release passed before parking.
    BeforeRelease,
    /// The sample was at or after the release. The call did not block or yield.
    ReleaseReached,
}

/// Why a periodic sleep could not advance its planned release.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PeriodicSleepError {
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
/// The call never returns before the release. The outcome describes only the first clock
/// sample, not whether the thread blocked or when the scheduler ran it. A release marks the
/// planned start of an iteration, not a `SCHED_DEADLINE` completion deadline.
/// Call only from a thread context that permits blocking.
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
///     thread::{PeriodicSleepError, sleep_periodic},
///     time::{Duration, Instant},
/// };
///
/// fn sample_periodically(mut sample: impl FnMut()) -> Result<(), PeriodicSleepError> {
///     let period = Duration::from_millis(20);
///     let mut release = Instant::now();
///     loop {
///         sample();
///         sleep_periodic(&mut release, period)?;
///     }
/// }
/// ```
#[track_caller]
pub fn sleep_periodic(
    previous_release: &mut Instant,
    period: Duration,
) -> Result<PeriodicSleepOutcome, PeriodicSleepError> {
    sleep_periodic_with(previous_release, period, Instant::now, sleep_until)
}

fn sleep_periodic_with(
    previous_release: &mut Instant,
    period: Duration,
    sample_now: impl FnOnce() -> Instant,
    wait_until: impl FnOnce(MonotonicDeadline),
) -> Result<PeriodicSleepOutcome, PeriodicSleepError> {
    if period.is_zero() {
        return Err(PeriodicSleepError::ZeroPeriod);
    }
    let release = previous_release
        .checked_add(period)
        .ok_or(PeriodicSleepError::DeadlineOverflow)?;
    let deadline = u64::try_from(release.0.as_nanos())
        .ok()
        .and_then(MonotonicDeadline::from_nanos)
        .ok_or(PeriodicSleepError::DeadlineOverflow)?;
    let outcome = if sample_now().0 < release.0 {
        wait_until(deadline);
        PeriodicSleepOutcome::BeforeRelease
    } else {
        PeriodicSleepOutcome::ReleaseReached
    };
    *previous_release = release;
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use ax_runtime::task::time::KTIME_MAX_NANOS;

    use super::*;

    fn instant(nanos: u64) -> Instant {
        Instant(Duration::from_nanos(nanos))
    }

    #[test]
    fn advances_one_planned_release_at_a_time() {
        use PeriodicSleepOutcome::{BeforeRelease, ReleaseReached};

        let anchor = instant(100);
        let period = Duration::from_nanos(10);
        for (now, expected) in [
            (109, BeforeRelease),
            (110, ReleaseReached),
            (111, ReleaseReached),
        ] {
            let mut release = anchor;
            let mut waited = None;
            let outcome = sleep_periodic_with(
                &mut release,
                period,
                || instant(now),
                |deadline| {
                    waited = Some(deadline.as_nanos());
                },
            );
            assert_eq!(outcome, Ok(expected), "sample={now}");
            assert_eq!(waited, (expected == BeforeRelease).then_some(110));
            assert_eq!(release.0, Duration::from_nanos(110));
        }

        let mut release = anchor;
        for (planned, expected) in [
            (110, ReleaseReached),
            (120, ReleaseReached),
            (130, BeforeRelease),
        ] {
            let outcome = sleep_periodic_with(
                &mut release,
                period,
                || instant(125),
                |deadline| {
                    assert_eq!(deadline.as_nanos(), 130);
                },
            );
            assert_eq!(outcome, Ok(expected));
            assert_eq!(release.0, Duration::from_nanos(planned));
        }
    }

    #[test]
    fn rejects_invalid_periods_without_moving_the_release() {
        use PeriodicSleepError::{DeadlineOverflow, ZeroPeriod};

        let anchor = Duration::from_nanos(100);
        let mut release = Instant(anchor);
        let not_sampled = || panic!("an invalid period must not sample the clock");
        let no_wait = |_| panic!("unexpected wait");
        for (period, error) in [
            (Duration::ZERO, ZeroPeriod),
            (Duration::MAX, DeadlineOverflow),
            (Duration::from_nanos(u64::MAX), DeadlineOverflow),
        ] {
            assert_eq!(
                sleep_periodic_with(&mut release, period, not_sampled, no_wait),
                Err(error)
            );
            assert_eq!(release.0, anchor);
        }
        let period = Duration::from_nanos(1);
        assert_eq!(
            sleep_periodic_with(
                &mut release,
                period,
                || instant(100),
                |deadline| {
                    assert_eq!(deadline.as_nanos(), 101);
                }
            ),
            Ok(PeriodicSleepOutcome::BeforeRelease)
        );
        assert_eq!(release.0, anchor + period);

        let limit = Duration::from_nanos(KTIME_MAX_NANOS);
        let mut release = Instant(limit - period);
        assert_eq!(
            sleep_periodic_with(&mut release, period, || instant(KTIME_MAX_NANOS), no_wait),
            Ok(PeriodicSleepOutcome::ReleaseReached)
        );
        assert_eq!(release.0, limit);
        assert_eq!(
            sleep_periodic_with(&mut release, period, not_sampled, no_wait),
            Err(DeadlineOverflow)
        );
        assert_eq!(release.0, limit);
    }
}
