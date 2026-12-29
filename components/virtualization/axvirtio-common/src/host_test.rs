//! Host-only synchronization for transport reset tests.
use std::{
    cell::Cell,
    sync::mpsc::{self, Receiver, Sender},
    thread::{self, JoinHandle},
    time::Duration,
};

std::thread_local! {
    static DRAIN: Cell<Option<(Sender<()>, Receiver<()>)>> = const { Cell::new(None) };
}

/// Starts a reset and returns once it has observed an outstanding permit
/// after closing admission. Send one message after releasing that permit to
/// resume the bounded drain without spending its spin budget on host scheduling.
pub fn pause_at_reset_drain<T: Send + 'static>(
    reset: impl FnOnce() -> T + Send + 'static,
) -> (Sender<()>, JoinHandle<T>) {
    let (entered, draining) = mpsc::channel();
    let (resume, released) = mpsc::channel();
    let worker = thread::spawn(move || {
        DRAIN.set(Some((entered, released)));
        reset()
    });
    draining
        .recv_timeout(Duration::from_secs(2))
        .expect("reset did not reach a busy drain");
    (resume, worker)
}

pub(crate) fn observe_drain() {
    if let Some((entered, released)) = DRAIN.take() {
        entered.send(()).unwrap();
        released.recv().expect("reset test ended while draining");
    }
}
