use ax_api::{ApiError, ApiResult, task::ax_sleep_until, time::AxTimeValue};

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
/// Initialize `previous_release` with [`Instant::now`]. Each successful call advances it by
/// `period` from the previous planned release, not from the current time. A constant period
/// preserves the initial phase even when work runs late. Missed periods are not skipped.
///
/// A successful call never returns before the release. The outcome describes only the first clock
/// sample, not whether the thread blocked or when the scheduler ran it. A release marks the
/// planned start of an iteration, not a `SCHED_DEADLINE` completion deadline.
/// Call only from a thread context that permits blocking.
///
/// # Errors
///
/// A zero period or an unrepresentable release returns an error without changing
/// `previous_release` or waiting.
///
/// # Panics
///
/// Like [`crate::thread::sleep_until`], panics if the scheduler cannot perform the wait.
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
    sleep_periodic_with(previous_release, period, ax_sleep_until)
}

#[track_caller]
fn sleep_periodic_with(
    previous_release: &mut Instant,
    period: Duration,
    wait_until: impl FnOnce(AxTimeValue) -> ApiResult<bool>,
) -> Result<PeriodicSleepOutcome, PeriodicSleepError> {
    if period.is_zero() {
        return Err(PeriodicSleepError::ZeroPeriod);
    }
    let release = previous_release
        .checked_add(period)
        .ok_or(PeriodicSleepError::DeadlineOverflow)?;
    let outcome = match wait_until(release.0) {
        Ok(true) => PeriodicSleepOutcome::BeforeRelease,
        Ok(false) => PeriodicSleepOutcome::ReleaseReached,
        Err(ApiError::InvalidInput) => return Err(PeriodicSleepError::DeadlineOverflow),
        Err(error) => panic!("periodic sleep failed: {error}"),
    };
    *previous_release = release;
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advances_one_planned_release_at_a_time() {
        use PeriodicSleepOutcome::{BeforeRelease, ReleaseReached};

        let mut release = Instant(Duration::from_nanos(100));
        let period = Duration::from_nanos(10);
        // The first two releases have passed; the third is still in the future.
        for (planned, before_release, expected) in [
            (110, false, ReleaseReached),
            (120, false, ReleaseReached),
            (130, true, BeforeRelease),
        ] {
            let planned = Duration::from_nanos(planned);
            let outcome = sleep_periodic_with(&mut release, period, |deadline| {
                assert_eq!(deadline, planned);
                Ok(before_release)
            });
            assert_eq!(outcome, Ok(expected));
            assert_eq!(release.0, planned);
        }
    }

    #[test]
    fn rejects_invalid_periods_without_moving_the_release() {
        use PeriodicSleepError::{DeadlineOverflow, ZeroPeriod};

        let anchor = Duration::from_nanos(100);
        let mut release = Instant(anchor);
        let no_wait = |_| panic!("invalid periods must not call checked sleep");
        for (period, error) in [
            (Duration::ZERO, ZeroPeriod),
            (Duration::MAX, DeadlineOverflow),
        ] {
            assert_eq!(
                sleep_periodic_with(&mut release, period, no_wait),
                Err(error)
            );
            assert_eq!(release.0, anchor);
        }

        let period = Duration::from_nanos(10);
        let rejected = sleep_periodic_with(&mut release, period, |_| Err(ApiError::InvalidInput));
        assert_eq!(rejected, Err(DeadlineOverflow));
        assert_eq!(release.0, anchor);
    }

    #[test]
    #[should_panic(expected = "periodic sleep failed")]
    fn non_input_errors_are_not_deadline_overflow() {
        let mut release = Instant(Duration::ZERO);
        let _ = sleep_periodic_with(&mut release, Duration::from_secs(1), |_| {
            Err(ApiError::OperationNotSupported)
        });
    }
}
