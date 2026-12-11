//! Ordered committed points for GPU work.
//!
//! A [`Timeline`] tracks the points one device owner submitted and the fence
//! that reports each point's real terminal result. Results become visible in
//! submission order, so a later success never overtakes an earlier unfinished
//! point and a failure is that point's own terminal state.
//!
//! This layer stops at native ordered points: Linux's "at least this point" and
//! binary `WAIT_ANY` semantics, and the value space a caller exposes, belong to
//! the DRM syncobj and sync_file adapters above it. A zero value, an untracked
//! gap and a retired point are not successes here ([`TimelineError::Untracked`]).
//!
//! One owner (`Timeline`) issues points and each point has one completion
//! authority ([`TimelineSignal`]). Every operation runs in task context: state
//! lives behind the scheduler mutex, and a fence result and its wakeup are
//! published after that lock is released.

use alloc::{collections::VecDeque, sync::Arc};
use core::{cmp::Ordering, num::NonZeroU64};

use ax_task::sync::Mutex;

use crate::fence::{Fence, FenceFailure, FenceSignal};

/// Ordered record of the points one device owner submitted.
///
/// There is no `Drop` hook: dropping the owner neither closes the timeline nor
/// cancels placeholders, and it must not take the scheduler lock. The resource
/// owner calls [`Timeline::close`] in task context before releasing it. An
/// outstanding [`TimelineSignal`] keeps its own reference to the state, so it
/// still records and publishes after the owner is gone.
pub struct Timeline {
    inner: Arc<Mutex<Inner>>,
}

impl Timeline {
    /// Creates an empty timeline; [`Timeline::try_new`] reports allocation
    /// failure instead of aborting.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner::new())),
        }
    }

    /// Fallible [`Timeline::new`].
    pub fn try_new() -> Result<Self, TimelineError> {
        let inner = Arc::try_new(Mutex::new(Inner::new())).map_err(|_| TimelineError::NoMemory)?;
        Ok(Self { inner })
    }

    /// Returns a point's read side, tracking a placeholder when the value is
    /// ahead of the submitted points.
    ///
    /// Observing ahead of submission is how a reader waits for a point that
    /// [`Timeline::issue`] commits later: the placeholder's fence is the one
    /// submission completes. A tracked placeholder blocks committing past it
    /// until [`Timeline::cancel_future`] drops it. A value at or below the
    /// submitted points with no record returns [`TimelineError::Untracked`];
    /// a value ahead of them returns [`TimelineError::Closed`] after
    /// [`Timeline::close`]. Reading a still-tracked point stays available.
    pub fn observe(&self, value: NonZeroU64) -> Result<TimelinePoint, TimelineError> {
        let fence = self.inner.lock().observe(value)?;
        Ok(TimelinePoint { value, fence })
    }

    /// Commits `value` and hands out its single completion authority.
    ///
    /// `value` must be ahead of every submitted point and the high watermark is
    /// never lowered: a repeat reports [`TimelineError::Duplicate`] and a value
    /// behind the prefix reports [`TimelineError::Passed`]. A placeholder at
    /// exactly `value` is reused, so its existing readers see the result; a
    /// placeholder below `value` would block the ordered publish, so this
    /// reports [`TimelineError::UncommittedFuture`] and the owner cancels that
    /// placeholder instead of this call skipping it.
    pub fn issue(&self, value: NonZeroU64) -> Result<TimelineSignal, TimelineError> {
        self.inner.lock().submit(value)?;
        Ok(TimelineSignal {
            timeline: Arc::clone(&self.inner),
            value,
        })
    }

    /// Cancels one placeholder and publishes [`FenceFailure::Canceled`] on its
    /// read side, outside the timeline lock.
    ///
    /// The canceled identity is that placeholder's own fence, not the submitted
    /// history: canceling moves no submitted point, whose result still comes
    /// only from its [`TimelineSignal`] holder. The same value may be observed
    /// or issued again while it is still ahead of the prefix and gets a new
    /// fence; the canceled fence stays canceled, and no lookup is keyed by the
    /// raw value across the two.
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

    /// Stops admitting points and cancels every placeholder.
    ///
    /// New commits and new placeholders are refused; reading a still-tracked
    /// point stays available. Placeholders are taken one at a time and canceled
    /// after the lock is released, so closing needs no allocation and never
    /// takes the ordered publish authority. Submitted points are untouched:
    /// closing does not cancel device work, does not pretend the device stopped,
    /// and an outstanding [`TimelineSignal`] still records and publishes its
    /// result in order afterwards. Task context only; a repeated call cancels
    /// whatever placeholders remain.
    pub fn close(&self) {
        self.inner.lock().close();
        loop {
            let signal = {
                let mut inner = self.inner.lock();
                inner.take_future()
            };
            let Some(signal) = signal else {
                return;
            };
            signal.complete(Err(FenceFailure::Canceled));
        }
    }

    /// Highest point whose result has been published.
    ///
    /// Published points are retired, so a value at or below this one has no
    /// result to look up any more; it does not claim an untracked gap completed.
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
/// Cloning keeps the same point. The fence reports the result its owning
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
/// Only [`Timeline::issue`] hands this out and it cannot be cloned. Holding it
/// is not proof that the device stopped, and dropping it neither completes the
/// point nor publishes a result: an owner that loses the device reports the
/// real terminal state through [`TimelineSignal::complete`].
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

    /// Records the point's real result and publishes every point that is ready,
    /// in order.
    ///
    /// The lock is held only to store the result. The writer that wins the
    /// single publish authority takes each ready point's fence, releases the
    /// lock, publishes outside it, and then retires the point; other writers
    /// just record theirs. Walking the sequence front to back is what keeps a
    /// later point from being reported first and keeps a point that became ready
    /// during publishing from losing its wakeup.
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
    #[error("timeline is closed to new points")]
    Closed,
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
/// completion authority: a placeholder may still be canceled, a submitted point
/// still needs its result, and a point whose result is recorded still has to be
/// published in order.
enum PointState {
    /// Observed before submission. It blocks committing past it.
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
/// exercised without a task runtime. Points are ordered by value and every
/// submitted point sits at or below `last_submitted`, so the deque is a
/// submitted prefix followed by placeholders: both the commit boundary and the
/// publish front are found by binary search, and only the front is popped.
struct Inner {
    /// Tracked points in ascending value order; the front publishes next.
    points: VecDeque<Tracked>,
    /// Highest submitted point. Points are non-zero, so 0 means none yet.
    last_submitted: u64,
    /// Highest published point. Retired history is not kept.
    published_through: u64,
    /// Whether a writer owns the ordered publish sequence.
    publishing: bool,
    /// Whether new points and new placeholders are refused.
    closed: bool,
}

impl Inner {
    const fn new() -> Self {
        Self {
            points: VecDeque::new(),
            last_submitted: 0,
            published_through: 0,
            publishing: false,
            closed: false,
        }
    }

    fn find(&self, value: NonZeroU64) -> Option<usize> {
        self.points
            .binary_search_by(|point| point.value.cmp(&value))
            .ok()
    }

    /// Index of the earliest point above the submitted prefix, which is also
    /// where a submitted point at that value would be inserted.
    fn boundary(&self) -> usize {
        let last_submitted = self.last_submitted;
        match self.points.binary_search_by(|point| {
            if point.value.get() <= last_submitted {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }) {
            Ok(index) | Err(index) => index,
        }
    }

    /// Removes a point's state, leaving [`PointState::Publishing`] in place so
    /// the caller installs the next state or restores the old one.
    fn take_point_state(&mut self, index: usize) -> PointState {
        core::mem::replace(&mut self.points[index].state, PointState::Publishing)
    }

    fn restore_point_state(&mut self, index: usize, state: PointState) {
        self.points[index].state = state;
    }

    /// Returns the point's read side, creating a placeholder ahead of the prefix.
    ///
    /// The lookup is by value, and its insertion point is kept: placeholders
    /// must stay ordered by value, which is not the submitted-prefix boundary.
    fn observe(&mut self, value: NonZeroU64) -> Result<Fence, TimelineError> {
        let index = match self
            .points
            .binary_search_by(|point| point.value.cmp(&value))
        {
            Ok(index) => return Ok(self.points[index].fence.clone()),
            Err(index) => index,
        };
        if value.get() <= self.last_submitted {
            return Err(TimelineError::Untracked(value));
        }
        if self.closed {
            return Err(TimelineError::Closed);
        }
        self.track_future(index, value)
    }

    fn track_future(&mut self, index: usize, value: NonZeroU64) -> Result<Fence, TimelineError> {
        self.points
            .try_reserve(1)
            .map_err(|_| TimelineError::NoMemory)?;
        let (fence, signal) = Fence::try_pair().map_err(|_| TimelineError::NoMemory)?;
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
    /// exactly that value. The monotonic gate and the partition boundary keep a
    /// commit off the submitted points.
    fn submit(&mut self, value: NonZeroU64) -> Result<(), TimelineError> {
        if value.get() <= self.last_submitted {
            return Err(match self.find(value) {
                Some(_) => TimelineError::Duplicate(value),
                None => TimelineError::Passed(value),
            });
        }
        if self.closed {
            return Err(TimelineError::Closed);
        }
        let index = self.boundary();
        let existing = self.points.get(index).map(|point| point.value);
        let tracked = match existing {
            Some(existing) => match existing.cmp(&value) {
                // Only placeholders sit above the prefix, and one below the new
                // point would block the ordered publish.
                Ordering::Less => return Err(TimelineError::UncommittedFuture(existing)),
                Ordering::Equal => self.bind(index, value),
                Ordering::Greater => self.track_submitted(index, value),
            },
            None => self.track_submitted(index, value),
        };
        tracked?;
        self.last_submitted = value.get();
        Ok(())
    }

    fn bind(&mut self, index: usize, value: NonZeroU64) -> Result<(), TimelineError> {
        let state = self.take_point_state(index);
        match state {
            PointState::Future(signal) => {
                self.restore_point_state(index, PointState::Submitted(signal));
                Ok(())
            }
            other => {
                self.restore_point_state(index, other);
                Err(TimelineError::Duplicate(value))
            }
        }
    }

    fn track_submitted(&mut self, index: usize, value: NonZeroU64) -> Result<(), TimelineError> {
        self.points
            .try_reserve(1)
            .map_err(|_| TimelineError::NoMemory)?;
        let (fence, signal) = Fence::try_pair().map_err(|_| TimelineError::NoMemory)?;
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

    /// Removes the earliest placeholder, leaving the submitted prefix alone.
    fn take_future(&mut self) -> Option<FenceSignal> {
        let index = self.boundary();
        if index == self.points.len() {
            return None;
        }
        let state = self.take_point_state(index);
        match state {
            PointState::Future(signal) => {
                self.points.remove(index);
                Some(signal)
            }
            other => {
                self.restore_point_state(index, other);
                None
            }
        }
    }

    /// Refuses new points from now on; the caller cancels placeholders.
    fn close(&mut self) {
        self.closed = true;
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

    /// Retires the point the current authority just published.
    ///
    /// That point is the front by construction, so this checks the identity it
    /// took and pops the front instead of searching. A mismatch means the state
    /// machine lost a point; continuing would publish out of order, so it is
    /// reported instead of silently returning to the publish loop.
    fn retire(&mut self, value: NonZeroU64) {
        let front = self
            .points
            .front_mut()
            .expect("published point is still tracked");
        assert!(
            front.value == value && matches!(front.state, PointState::Publishing),
            "retired point is not the publishing front"
        );
        self.points.pop_front();
        self.published_through = self.published_through.max(value.get());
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
                    // writer that records the next result continues, including
                    // a point that became ready while this publisher held it.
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

    // These drive the ordered state machine without a task runtime: handing a
    // result to a fence wakes the scheduler-owned wait queue, so the tests stop
    // right before that publication and assert the rules that decide it.
    fn point(value: u64) -> NonZeroU64 {
        NonZeroU64::new(value).expect("test points are non-zero")
    }

    fn submitted(inner: &mut Inner, value: NonZeroU64) {
        inner.observe(value).expect("placeholder");
        inner.submit(value).expect("commit");
    }

    #[test]
    fn placeholders_and_commits_follow_value_order() {
        let mut inner = Inner::new();
        let (first, second) = (point(4), point(9));
        let first_fence = inner.observe(first).expect("placeholder");
        let second_fence = inner.observe(second).expect("placeholder");
        assert_eq!(first_fence.result(), None);

        // Placeholders are stored by value, and re-observing a tracked point
        // returns its own fence instead of creating another one.
        assert_eq!(inner.points.front().map(|point| point.value), Some(first));
        assert_eq!(inner.points.back().map(|point| point.value), Some(second));
        assert!(first_fence.same_state(&inner.observe(first).expect("tracked")));
        assert!(second_fence.same_state(&inner.observe(second).expect("tracked")));
        assert_eq!(inner.points.len(), 2, "observations reused their points");

        inner.submit(first).expect("commit");
        assert!(matches!(inner.points[0].state, PointState::Submitted(_)));
        // A submitted point keeps its single authority.
        assert_eq!(inner.submit(first), Err(TimelineError::Duplicate(first)));
        inner.submit(second).expect("commit");

        // The later point reports first; publishing must not skip the pending
        // earlier point, and the failure stays with the point that reported it.
        inner
            .record(second, Err(FenceFailure::Device))
            .expect("record");
        assert!(inner.take_ready().is_none());
        inner.record(first, Ok(())).expect("record");

        let published = inner.take_ready().expect("first is ready");
        assert_eq!((published.value, published.result), (first, Ok(())));
        inner.retire(published.value);

        let published = inner.take_ready().expect("second is ready");
        assert_eq!(
            (published.value, published.result),
            (second, Err(FenceFailure::Device))
        );
    }

    #[test]
    fn placeholder_is_canceled_as_its_own_identity() {
        let mut inner = Inner::new();
        let observed = point(3);
        let first = inner.observe(observed).expect("placeholder");
        assert_eq!(
            inner.submit(point(5)),
            Err(TimelineError::UncommittedFuture(observed))
        );

        let signal = inner.cancel_future(observed).expect("placeholder");
        assert_eq!(
            inner.cancel_future(observed).err(),
            Some(TimelineError::InvalidCancel(observed))
        );

        // The value is still ahead of the prefix, so observing it again is a new
        // identity; the canceled fence is never handed out again.
        let again = inner.observe(observed).expect("placeholder");
        assert!(!first.same_state(&again));
        inner.submit(observed).expect("commit");

        assert_eq!(
            inner.submit(observed),
            Err(TimelineError::Duplicate(observed))
        );
        assert_eq!(inner.submit(point(2)), Err(TimelineError::Passed(point(2))));
        assert_eq!(
            inner.observe(point(2)).err(),
            Some(TimelineError::Untracked(point(2)))
        );
        drop(signal);
    }

    #[test]
    fn retired_history_is_not_a_result() {
        let mut inner = Inner::new();
        let value = point(1);
        let reader = inner.observe(value).expect("placeholder");
        inner.submit(value).expect("commit");
        inner.record(value, Ok(())).expect("record");

        let published = inner.take_ready().expect("ready");
        inner.retire(published.value);
        assert!(inner.points.is_empty(), "published points are retired");
        assert_eq!(inner.published_through, value.get());
        assert_eq!(
            inner.observe(value).err(),
            Some(TimelineError::Untracked(value))
        );
        // Only the point's own authority writes its fence.
        assert_eq!(reader.result(), None);
    }

    #[test]
    fn close_cancels_placeholders_and_keeps_committed_points() {
        let mut inner = Inner::new();
        let committed = point(1);
        let placeholder = point(2);
        submitted(&mut inner, committed);
        inner.observe(placeholder).expect("placeholder");

        inner.close();
        // Reading a retained point stays available; nothing new is admitted.
        assert!(inner.observe(committed).is_ok());
        assert_eq!(inner.observe(point(5)).err(), Some(TimelineError::Closed));
        assert_eq!(inner.submit(point(3)).err(), Some(TimelineError::Closed));

        // Placeholders are handed out for cancellation one at a time and never
        // turned into successes.
        let canceled = inner.take_future().expect("placeholder");
        assert!(inner.take_future().is_none());
        assert_eq!(
            inner.observe(placeholder).err(),
            Some(TimelineError::Closed)
        );

        // A really committed point still records and retires after closing.
        inner.record(committed, Ok(())).expect("record");
        let published = inner.take_ready().expect("committed point is ready");
        assert_eq!((published.value, published.result), (committed, Ok(())));
        inner.retire(published.value);
        assert_eq!(inner.published_through, committed.get());
        drop(canceled);
    }
}
