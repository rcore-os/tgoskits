use loom::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering, fence},
    },
    thread,
};

// The wake_q store/load litmus: a coalesced selector must not be paired
// with a drainer that misses the state published before that selection.
#[test]
fn coalesced_wake_observes_published_state() {
    loom::model(|| {
        let linked = Arc::new(AtomicBool::new(true));
        let wakeable = Arc::new(AtomicBool::new(false));
        let selector = {
            let linked = linked.clone();
            let wakeable = wakeable.clone();
            thread::spawn(move || {
                wakeable.store(true, Ordering::Release);
                fence(Ordering::SeqCst);
                linked
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
            })
        };
        let drainer = thread::spawn(move || {
            linked.store(false, Ordering::Release);
            fence(Ordering::SeqCst);
            wakeable.load(Ordering::Acquire)
        });
        let coalesced = selector.join().unwrap();
        let observed = drainer.join().unwrap();
        assert!(
            !coalesced || observed,
            "coalesced wake missed the published wait state"
        );
    });
}
