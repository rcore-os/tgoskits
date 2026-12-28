//! Graphics task locks and completion waits. Host tests do not have kernel tasks.

#[cfg(not(all(
    feature = "host-test",
    not(any(axtest, target_os = "none", target_os = "uefi"))
)))]
pub(crate) use ax_task::sync::{Mutex, WaitQueue};
#[cfg(all(
    feature = "host-test",
    not(any(axtest, target_os = "none", target_os = "uefi"))
))]
pub(crate) use host::{Mutex, WaitQueue};

#[cfg(all(
    feature = "host-test",
    not(any(axtest, target_os = "none", target_os = "uefi"))
))]
mod host {
    extern crate std;

    #[cfg(test)]
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::{
        sync::{Condvar, Mutex as StdMutex, MutexGuard},
        time::{Duration, Instant},
    };

    pub(crate) struct Mutex<T>(StdMutex<T>);

    impl<T> Mutex<T> {
        pub(crate) const fn new(value: T) -> Self {
            Self(StdMutex::new(value))
        }

        pub(crate) fn lock(&self) -> MutexGuard<'_, T> {
            self.0.lock().expect("host graphics mutex poisoned")
        }
    }

    /// Task-context host wait channel owned by a registration or fence.
    pub(crate) struct WaitQueue {
        generation: Mutex<u64>,
        changed: Condvar,
        #[cfg(test)]
        conditional_parks: AtomicUsize,
    }

    impl WaitQueue {
        pub(crate) const fn new() -> Self {
            Self {
                generation: Mutex::new(0),
                changed: Condvar::new(),
                #[cfg(test)]
                conditional_parks: AtomicUsize::new(0),
            }
        }

        pub(crate) fn notify_all(&self) {
            let mut generation = self.generation.lock();
            *generation = generation.wrapping_add(1);
            self.changed.notify_all();
        }

        /// Returns true only if the wait timed out.
        pub(crate) fn wait_timeout(&self, timeout: Duration) -> bool {
            let generation = self.generation.lock();
            let seen = *generation;
            let (_generation, result) = self
                .changed
                .wait_timeout_while(generation, timeout, |generation| *generation == seen)
                .expect("host graphics wait queue poisoned");
            result.timed_out()
        }

        /// Returns true on timeout, or false when the condition is satisfied.
        pub(crate) fn wait_timeout_until(
            &self,
            timeout: Duration,
            condition: impl Fn() -> bool,
        ) -> bool {
            let start = Instant::now();
            loop {
                let seen = *self.generation.lock();
                // A device query may take the control lock and publish a wake
                // itself, so do not hold the wait mutex during the predicate.
                if condition() {
                    return false;
                }
                let generation = self.generation.lock();
                let remaining = timeout.saturating_sub(start.elapsed());
                if remaining.is_zero() {
                    return true;
                }
                if *generation == seen {
                    // The generation check closes the race between testing
                    // the condition and parking on the condvar.
                    #[cfg(test)]
                    self.conditional_parks.fetch_add(1, Ordering::Relaxed);
                    let (_generation, _) = self
                        .changed
                        .wait_timeout(generation, remaining)
                        .expect("host graphics wait queue poisoned");
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use core::cell::Cell;

        use super::{Duration, Ordering, WaitQueue};

        #[test]
        fn host_wait_rechecks_a_notification_sent_during_its_query() {
            let queue = WaitQueue::new();
            let complete = Cell::new(false);
            assert!(!queue.wait_timeout_until(Duration::from_secs(1), || {
                if complete.replace(true) {
                    return true;
                }
                queue.notify_all();
                false
            }));
            assert_eq!(
                queue.conditional_parks.load(Ordering::Relaxed),
                0,
                "the wake during the query must prevent a park, not be recovered by timeout"
            );
        }
    }
}
