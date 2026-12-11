//! Ordered committed points for GPU work.
//!
//! A [`Timeline`] tracks the exact points a device owner submitted together
//! with the fence that reports each point's real terminal outcome. Results
//! become visible in submission order: a point publishes only after every
//! earlier submitted point has published, so a later success is never reported
//! ahead of an unfinished predecessor, and a failure is that point's own
//! terminal state instead of an invented outcome for the others.
//!
//! This layer stops at native ordered points. Linux's "at least this point"
//! and binary `WAIT_ANY` semantics, and the meaning of the value space exposed
//! to a caller, belong to the DRM syncobj and sync_file adapters built on top:
//! a zero value, an untracked gap, and a point whose result was already
//! published and retired are all *not* observable successes here
//! ([`TimelineError::Untracked`]).
//!
//! Every operation runs in task context. The timeline state lives behind the
//! scheduler-owned mutex; a fence result and its wakeup are published after
//! that lock is released, and no device lock, IRQ callback or sleep is taken
//! while it is held.

use alloc::{sync::Arc, vec::Vec};
use core::num::NonZeroU64;

use ax_task::sync::Mutex;

use crate::fence::{Fence, FenceFailure, FenceSignal};

/// Ordered record of the points a device owner submitted.
///
/// The owner keeps this object and calls [`Timeline::issue`] for every point it
/// really committed; readers obtain a [`TimelinePoint`] through
/// [`Timeline::observe`]. Only the owner can issue, and each issued point has
/// exactly one [`TimelineSignal`] carrying its completion authority.
pub struct Timeline {
    inner: Arc<Mutex<Inner>>,
}

impl Timeline {
    /// Creates an empty timeline.
    ///
    /// The only allocation here is the timeline state itself. Task paths that
    /// must report allocation failure use [`Timeline::try_new`].
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner::new())),
        }
    }

    /// Fallible [`Timeline::new`] for callers that report allocation failure
    /// instead of aborting the kernel.
    pub fn try_new() -> Result<Self, TimelineError> {
        let inner = Arc::try_new(Mutex::new(Inner::new())).map_err(|_| TimelineError::NoMemory)?;
        Ok(Self { inner })
    }

    /// Returns a point's read side, tracking it as a not-yet-submitted
    /// placeholder when it is ahead of the submitted points.
    ///
    /// Observing ahead of submission is the supported way to wait for a point
    /// that a later [`Timeline::issue`] commits: the returned [`TimelinePoint`]
    /// keeps the very fence that submission completes. Such a placeholder
    /// blocks committing past it, so the owner cancels it through
    /// [`Timeline::cancel_future`] when the point will not be submitted after
    /// all.
    ///
    /// A value at or below the submitted points with no tracked record is not
    /// queryable: this returns [`TimelineError::Untracked`] rather than
    /// reporting some older point's result.
    pub fn observe(&self, value: NonZeroU64) -> Result<TimelinePoint, TimelineError> {
        let fence = self.inner.lock().observe(value)?;
        Ok(TimelinePoint { value, fence })
    }

    /// Commits `value` and hands out its single completion authority.
    ///
    /// `value` must be ahead of every submitted point. A placeholder observed
    /// at exactly `value` is reused, so its existing readers see the result.
    /// A placeholder observed below `value` would block the ordered publish,
    /// so this returns [`TimelineError::UncommittedFuture`]: the owner cancels
    /// that placeholder explicitly instead of this call silently skipping it.
    pub fn issue(&self, value: NonZeroU64) -> Result<TimelineSignal, TimelineError> {
        {
            let mut inner = self.inner.lock();
            inner.submit(value)?;
            inner.last_submitted = value.get();
        }
        Ok(TimelineSignal {
            timeline: Arc::clone(&self.inner),
            value,
        })
    }

    /// Discards a point that was observed but never submitted.
    ///
    /// Only a placeholder can be canceled. A submitted point's terminal result
    /// comes from its [`TimelineSignal`] holder, which is the only caller with
    /// the device evidence for that result; canceling a point that was really
    /// accepted would invent a state the device never reached. The discarded
    /// point publishes [`FenceFailure::Canceled`] outside the timeline lock.
    pub fn cancel_future(&self, value: NonZeroU64) -> Result<(), TimelineError> {
        let (signal, authority) = {
            let mut inner = self.inner.lock();
            let signal = inner.cancel_future(value)?;
            (signal, inner.claim_publisher())
        };
        signal.complete(Err(FenceFailure::Canceled));
        if authority {
            publish(&self.inner);
        }
        Ok(())
    }

    /// Highest point whose result has been published.
    ///
    /// Published points are retired instead of retained, so a value at or
    /// below this one has no result to look up any more. It is not a claim
    /// that an untracked gap below it completed.
    pub fn published_through(&self) -> u64 {
        self.inner.lock().published_through
    }
}

impl Default for Timeline {
    fn default() -> Self {
        Self::new()
    }
}

/// Read-side reference to one point's result.
///
/// Cloning keeps the same point. The fence reports the result that the owning
/// [`TimelineSignal`] eventually publishes, and it is the only value a reader
/// should trust.
#[derive(Clone)]
pub struct TimelinePoint {
    value: NonZeroU64,
    fence: Fence,
}

impl TimelinePoint {
    /// The exact point this reference names.
    pub fn value(&self) -> NonZeroU64 {
        self.value
    }

    /// The fence reporting this point's own terminal result.
    pub fn fence(&self) -> &Fence {
        &self.fence
    }
}

/// Completion authority for exactly one submitted point.
///
/// Only [`Timeline::issue`] hands this out, it cannot be cloned, and holding it
/// is not proof that the device stopped. Dropping it neither completes the
/// point nor publishes a result, so an owner that loses the device reports the
/// terminal state explicitly through [`TimelineSignal::complete`] once it has
/// the real evidence.
#[must_use = "the issued point still needs its terminal result"]
pub struct TimelineSignal {
    timeline: Arc<Mutex<Inner>>,
    value: NonZeroU64,
}

impl TimelineSignal {
    /// The exact point this authority completes.
    pub fn value(&self) -> NonZeroU64 {
        self.value
    }

    /// Records the point's real terminal result and publishes every point that
    /// is now ready, in order.
    ///
    /// This writer holds the timeline lock only to store the result. The writer
    /// that wins the single publish authority takes each ready point's fence,
    /// releases the lock, and publishes outside it; every other writer just
    /// records its result and returns. Because the publisher walks the sequence
    /// from its front, it never reports a later point before an earlier one and
    /// never misses the wakeup of a point that became ready while it was
    /// publishing.
    pub fn complete(self, result: Result<(), FenceFailure>) -> Result<(), TimelineError> {
        let authority = {
            let mut inner = self.timeline.lock();
            inner.record(self.value, result)?;
            inner.claim_publisher()
        };
        if authority {
            publish(&self.timeline);
        }
        Ok(())
    }
}

/// Why a timeline operation was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TimelineError {
    #[error("timeline point state allocation failed")]
    NoMemory,
    #[error("point {0} has no result to observe any more")]
    Untracked(NonZeroU64),
    #[error("point {0} was already submitted")]
    Duplicate(NonZeroU64),
    #[error("point {0} is behind the submitted points")]
    Passed(NonZeroU64),
    #[error("observed point {0} must be canceled before submitting past it")]
    UncommittedFuture(NonZeroU64),
    #[error("point {0} is not an observed point")]
    InvalidCancel(NonZeroU64),
    #[error("point {0} is not an issued point awaiting its result")]
    NotSubmitted(NonZeroU64),
}

/// One tracked point with the completion authority it still holds.
struct Tracked {
    value: NonZeroU64,
    fence: Fence,
    state: PointState,
}

/// Lifecycle of one tracked point.
///
/// Every state except [`PointState::Publishing`] keeps the point's single
/// completion authority: a placeholder may still be canceled, a submitted
/// point still needs its result, and a point whose result is recorded still has
/// to be published in order.
enum PointState {
    /// Observed before submission. It blocks publishing past it.
    Future(FenceSignal),
    /// Issued, with a [`TimelineSignal`] that has not reported a result yet.
    Submitted(FenceSignal),
    /// Result recorded, waiting for the ordered publisher.
    SubmittedTerminal(FenceSignal, Result<(), FenceFailure>),
    /// Owned by the publisher until the result is visible.
    Publishing,
}

/// One point the publish authority took out of the sequence.
struct Publishing {
    value: NonZeroU64,
    signal: FenceSignal,
    result: Result<(), FenceFailure>,
}

/// Ordered state machine behind one [`Timeline`].
///
/// It owns no lock and no wait queue of its own, so the ordering rules can be
/// exercised without a task runtime.
struct Inner {
    /// Tracked points in ascending value order; the front publishes next.
    points: Vec<Tracked>,
    /// Highest point ever submitted. Points are non-zero, so 0 means none yet.
    last_submitted: u64,
    /// Highest point whose result is visible. Retired history is not kept.
    published_through: u64,
    /// Whether a writer currently owns the ordered publish sequence.
    publishing: bool,
}

impl Inner {
    const fn new() -> Self {
        Self {
            points: Vec::new(),
            last_submitted: 0,
            published_through: 0,
            publishing: false,
        }
    }

    fn find(&self, value: NonZeroU64) -> Option<usize> {
        self.points
            .binary_search_by(|point| point.value.cmp(&value))
            .ok()
    }

    fn insertion_point(&self, value: NonZeroU64) -> usize {
        self.points.partition_point(|point| point.value < value)
    }

    /// Removes a point's state, leaving [`PointState::Publishing`] in place so
    /// the caller either installs the next state or restores the old one.
    fn take_point_state(&mut self, index: usize) -> PointState {
        core::mem::replace(&mut self.points[index].state, PointState::Publishing)
    }

    fn restore_point_state(&mut self, index: usize, state: PointState) {
        self.points[index].state = state;
    }

    /// Returns the point's read side, creating a placeholder when it is ahead
    /// of the submitted points.
    fn observe(&mut self, value: NonZeroU64) -> Result<Fence, TimelineError> {
        if let Some(index) = self.find(value) {
            return Ok(self.points[index].fence.clone());
        }
        if value.get() <= self.last_submitted {
            return Err(TimelineError::Untracked(value));
        }
        self.track_future(value)
    }

    fn track_future(&mut self, value: NonZeroU64) -> Result<Fence, TimelineError> {
        self.points
            .try_reserve(1)
            .map_err(|_| TimelineError::NoMemory)?;
        let (fence, signal) = Fence::try_pair().map_err(|_| TimelineError::NoMemory)?;
        let index = self.insertion_point(value);
        self.points.insert(
            index,
            Tracked {
                value,
                fence: fence.clone(),
                state: PointState::Future(signal),
            },
        );
        Ok(fence)
    }

    /// Binds `value` to the point its owner commits, reusing a placeholder at
    /// exactly that value.
    fn submit(&mut self, value: NonZeroU64) -> Result<(), TimelineError> {
        // A placeholder below the new point would block the ordered publish.
        // Report it so the owner cancels it instead of leaving it behind.
        if let Some(pending) = self
            .points
            .iter()
            .find(|point| point.value < value && matches!(point.state, PointState::Future(_)))
        {
            return Err(TimelineError::UncommittedFuture(pending.value));
        }
        if let Some(index) = self.find(value) {
            let state = self.take_point_state(index);
            return match state {
                PointState::Future(signal) => {
                    self.restore_point_state(index, PointState::Submitted(signal));
                    Ok(())
                }
                other => {
                    self.restore_point_state(index, other);
                    Err(TimelineError::Duplicate(value))
                }
            };
        }
        if value.get() <= self.last_submitted {
            return Err(TimelineError::Passed(value));
        }
        self.points
            .try_reserve(1)
            .map_err(|_| TimelineError::NoMemory)?;
        let (fence, signal) = Fence::try_pair().map_err(|_| TimelineError::NoMemory)?;
        let index = self.insertion_point(value);
        self.points.insert(
            index,
            Tracked {
                value,
                fence,
                state: PointState::Submitted(signal),
            },
        );
        Ok(())
    }

    /// Records the terminal result of an issued point. It stays unpublished
    /// until every earlier submitted point has published.
    fn record(
        &mut self,
        value: NonZeroU64,
        result: Result<(), FenceFailure>,
    ) -> Result<(), TimelineError> {
        let Some(index) = self.find(value) else {
            return Err(TimelineError::NotSubmitted(value));
        };
        let state = self.take_point_state(index);
        match state {
            PointState::Submitted(signal) => {
                self.restore_point_state(index, PointState::SubmittedTerminal(signal, result));
                Ok(())
            }
            other => {
                self.restore_point_state(index, other);
                Err(TimelineError::NotSubmitted(value))
            }
        }
    }

    /// Removes a placeholder and returns its completion authority.
    fn cancel_future(&mut self, value: NonZeroU64) -> Result<FenceSignal, TimelineError> {
        let Some(index) = self.find(value) else {
            return Err(TimelineError::InvalidCancel(value));
        };
        let state = self.take_point_state(index);
        match state {
            PointState::Future(signal) => {
                self.points.remove(index);
                Ok(signal)
            }
            other => {
                self.restore_point_state(index, other);
                Err(TimelineError::InvalidCancel(value))
            }
        }
    }

    /// Takes the ordered publish authority when no writer holds it.
    fn claim_publisher(&mut self) -> bool {
        if self.publishing {
            return false;
        }
        self.publishing = true;
        true
    }

    /// Takes the next publishable point, which is the sequence front.
    fn take_ready(&mut self) -> Option<Publishing> {
        if self.points.is_empty() {
            return None;
        }
        let state = self.take_point_state(0);
        match state {
            PointState::SubmittedTerminal(signal, result) => {
                let value = self.points[0].value;
                Some(Publishing {
                    value,
                    signal,
                    result,
                })
            }
            other => {
                self.restore_point_state(0, other);
                None
            }
        }
    }

    /// Retires a point whose result is now visible.
    fn retire(&mut self, value: NonZeroU64) {
        let Some(index) = self.find(value) else {
            return;
        };
        if !matches!(self.points[index].state, PointState::Publishing) {
            return;
        }
        self.points.remove(index);
        self.published_through = value.get();
    }
}

/// Publishes ready points in order until the sequence stalls, then releases the
/// authority. The caller must already own it.
fn publish(timeline: &Mutex<Inner>) {
    loop {
        let step = {
            let mut inner = timeline.lock();
            match inner.take_ready() {
                Some(step) => step,
                None => {
                    // Nothing is publishable now: release the authority so the
                    // writer that records the next result continues the
                    // sequence, including a point that became ready while this
                    // publisher held it.
                    inner.publishing = false;
                    return;
                }
            }
        };
        let Publishing {
            value,
            signal,
            result,
        } = step;
        // Outside the lock: the fence result and its wakeup must not run under
        // the timeline lock.
        signal.complete(result);
        timeline.lock().retire(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Driving the ordered state machine needs no task runtime. Publishing a
    // result to a fence goes through the wait queue, which a host unit test
    // cannot wake without the scheduler, so these tests stop at the point
    // where a result would become visible and assert the ordering rules that
    // decide it. Terminal publication is left to the project runtime entry.
    fn point(value: u64) -> NonZeroU64 {
        NonZeroU64::new(value).expect("test points are non-zero")
    }

    #[test]
    fn reverse_order_failure_stays_with_its_own_point() {
        let mut inner = Inner::new();
        let first = point(1);
        let second = point(2);
        let first_fence = inner.observe(first).expect("placeholder");
        inner.observe(second).expect("placeholder");
        assert_eq!(first_fence.result(), None);
        inner.submit(first).expect("commit");
        inner.submit(second).expect("commit");

        // The later point reports first. The publisher must not skip the still
        // pending earlier point.
        inner
            .record(second, Err(FenceFailure::Device))
            .expect("record");
        assert!(inner.take_ready().is_none());

        inner.record(first, Ok(())).expect("record");
        let published = inner.take_ready().expect("first point is ready");
        assert_eq!(published.value, first);
        assert_eq!(published.result, Ok(()));
        inner.retire(published.value);

        let published = inner.take_ready().expect("second point is ready");
        assert_eq!(published.value, second);
        assert_eq!(published.result, Err(FenceFailure::Device));
    }

    #[test]
    fn observed_point_is_bound_by_its_exact_issue() {
        let mut inner = Inner::new();
        let value = point(4);
        let observed = inner.observe(value).expect("placeholder");
        assert_eq!(observed.result(), None);

        inner.submit(value).expect("commit");
        assert_eq!(inner.points.len(), 1, "the observed point was reused");
        assert!(matches!(inner.points[0].state, PointState::Submitted(_)));
        assert_eq!(inner.observe(value).expect("tracked").result(), None);

        // The pre-submission reader keeps the fence that carries the result.
        inner
            .record(value, Err(FenceFailure::Canceled))
            .expect("record");
        let published = inner.take_ready().expect("issued point is ready");
        assert_eq!(published.value, value);
        assert_eq!(published.result, Err(FenceFailure::Canceled));

        assert_eq!(inner.submit(value), Err(TimelineError::Duplicate(value)));
    }

    #[test]
    fn unissued_point_blocks_commit_until_canceled() {
        let mut inner = Inner::new();
        let observed = point(3);
        inner.observe(observed).expect("placeholder");

        assert_eq!(
            inner.submit(point(5)),
            Err(TimelineError::UncommittedFuture(observed))
        );
        let canceled = inner.cancel_future(observed).expect("placeholder");
        assert_eq!(
            inner.cancel_future(observed).err(),
            Some(TimelineError::InvalidCancel(observed))
        );

        inner.submit(point(5)).expect("commit");
        assert_eq!(
            inner.submit(point(5)),
            Err(TimelineError::Duplicate(point(5)))
        );
        assert_eq!(inner.submit(point(4)), Err(TimelineError::Passed(point(4))));
        assert_eq!(
            inner.observe(point(2)).err(),
            Some(TimelineError::Untracked(point(2)))
        );
        drop(canceled);
    }

    #[test]
    fn published_history_is_not_a_result() {
        let mut inner = Inner::new();
        let value = point(1);
        let fence = inner.observe(value).expect("placeholder");
        inner.submit(value).expect("commit");
        inner.record(value, Ok(())).expect("record");
        let published = inner.take_ready().expect("issued point is ready");
        inner.retire(published.value);

        assert!(inner.points.is_empty(), "published points are retired");
        assert_eq!(inner.published_through, value.get());
        assert_eq!(
            inner.observe(value).err(),
            Some(TimelineError::Untracked(value))
        );
        // Only the point's own completion authority writes its fence.
        assert_eq!(fence.result(), None);
    }
}
