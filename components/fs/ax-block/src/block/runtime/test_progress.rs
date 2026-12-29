//! Event counts shared by a fake device and its test driver.
use std::{
    sync::{Condvar, Mutex},
    time::Duration,
};

#[derive(Default)]
pub(super) struct Progress {
    count: Mutex<usize>,
    changed: Condvar,
}

impl Progress {
    pub(super) fn record(&self) {
        *self.count.lock().unwrap() += 1;
        self.changed.notify_all();
    }

    pub(super) fn get(&self) -> usize {
        *self.count.lock().unwrap()
    }

    #[track_caller]
    pub(super) fn wait_for(&self, expected: usize) {
        let (count, _) = self
            .changed
            .wait_timeout_while(
                self.count.lock().unwrap(),
                Duration::from_secs(2),
                |count| *count < expected,
            )
            .unwrap();
        assert_eq!(*count, expected, "unexpected number of device events");
    }
}

std::thread_local! {
    static EVENTS: std::cell::RefCell<Option<std::sync::mpsc::Sender<()>>> = const { std::cell::RefCell::new(None) };
}

/// Report one event per window or shutdown command on this caller thread.
/// The waiter may also block on channel capacity or IRQ quiescence first.
pub(super) fn observe(events: std::sync::mpsc::Sender<()>) {
    EVENTS.set(Some(events));
}

pub(super) fn checkpoint() {
    EVENTS.with_borrow(|events| {
        if let Some(events) = events {
            let _ = events.send(());
        }
    });
}
