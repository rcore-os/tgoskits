//! Exhaustive `loom` concurrency model checks for the FreeRTOS-style RTOS primitives.

use loom::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    thread,
};

#[test]
fn loom_rt_queue_isr_handoff_never_drops_in_irq_or_loses_wake() {
    loom::model(|| {
        struct ModelWaiter {
            notified: AtomicBool,
            handoff_complete: AtomicBool,
            woken: AtomicBool,
        }

        let state = Arc::new(Mutex::new((0usize, Option::<Arc<ModelWaiter>>::None)));
        let waiter = Arc::new(ModelWaiter {
            notified: AtomicBool::new(false),
            handoff_complete: AtomicBool::new(false),
            woken: AtomicBool::new(false),
        });
        let irq_dropped_last = Arc::new(AtomicBool::new(false));
        let received = Arc::new(AtomicBool::new(false));

        // Task thread registers waiter, checks buffer, or cancels on timeout.
        let task = {
            let state = Arc::clone(&state);
            let waiter = Arc::clone(&waiter);
            let received = Arc::clone(&received);
            thread::spawn(move || {
                {
                    let mut guard = state.lock().unwrap();
                    if guard.0 > 0 {
                        guard.0 -= 1;
                        received.store(true, Ordering::Release);
                        return;
                    }
                    guard.1 = Some(Arc::clone(&waiter));
                }
                // Simulate registration drop racing with ISR producer: must spin
                // until `handoff_complete` is observed under the lock whenever
                // `notified` became true.
                loop {
                    let mut guard = state.lock().unwrap();
                    if guard.1.as_ref().is_some_and(|w| Arc::ptr_eq(w, &waiter)) {
                        guard.1 = None;
                    }
                    let notified = waiter.notified.load(Ordering::Acquire);
                    if notified && !waiter.handoff_complete.load(Ordering::Acquire) {
                        drop(guard);
                        thread::yield_now();
                        continue;
                    }
                    if guard.0 > 0 {
                        guard.0 -= 1;
                        received.store(true, Ordering::Release);
                    }
                    break;
                }
                drop(waiter);
            })
        };

        // ISR producer pushes an item and wakes any registered waiter without
        // ever executing the final Arc drop inside IRQ context.
        let isr = {
            let state = Arc::clone(&state);
            let irq_dropped_last = Arc::clone(&irq_dropped_last);
            thread::spawn(move || {
                let popped = {
                    let mut guard = state.lock().unwrap();
                    guard.0 += 1;
                    if let Some(w) = guard.1.take() {
                        w.notified.store(true, Ordering::Release);
                        Some(w)
                    } else {
                        None
                    }
                };
                if let Some(w) = popped {
                    w.woken.store(true, Ordering::Release);
                    let _guard = state.lock().unwrap();
                    w.handoff_complete.store(true, Ordering::Release);
                    if Arc::strong_count(&w) == 1 {
                        irq_dropped_last.store(true, Ordering::Release);
                    }
                    drop(w);
                }
            })
        };

        task.join().unwrap();
        isr.join().unwrap();

        assert!(
            !irq_dropped_last.load(Ordering::Acquire),
            "IRQ handoff must never drop the final waiter Arc"
        );
        let guard = state.lock().unwrap();
        assert_eq!(
            guard.0 + usize::from(received.load(Ordering::Acquire)),
            1,
            "item must be either consumed or remain buffered"
        );
    });
}

#[test]
fn loom_event_group_clear_on_exit_honors_higher_priority_waiter() {
    loom::model(|| {
        #[derive(Clone, Copy)]
        struct WaiterSpec {
            priority: u8,
            clear_on_exit: bool,
        }

        let bits = Arc::new(Mutex::new(0u32));
        let waiters = Arc::new(Mutex::new(alloc::vec::Vec::<(WaiterSpec, Arc<AtomicU32>)>::new()));
        let high_obs = Arc::new(AtomicU32::new(0));
        let low_obs = Arc::new(AtomicU32::new(0));

        {
            let mut list = waiters.lock().unwrap();
            // Enqueue low-priority waiter first, high-priority waiter second.
            list.push((
                WaiterSpec {
                    priority: 10,
                    clear_on_exit: true,
                },
                Arc::clone(&low_obs),
            ));
            list.push((
                WaiterSpec {
                    priority: 80,
                    clear_on_exit: true,
                },
                Arc::clone(&high_obs),
            ));
        }

        let setter1 = {
            let bits = Arc::clone(&bits);
            let waiters = Arc::clone(&waiters);
            thread::spawn(move || {
                let mut b = bits.lock().unwrap();
                *b |= 0b01;
                let mut list = waiters.lock().unwrap();
                if (*b & 0b11) == 0b11 {
                    if let Some((idx, _)) = list
                        .iter()
                        .enumerate()
                        .max_by_key(|(_, (spec, _))| spec.priority)
                    {
                        let (spec, obs) = list.remove(idx);
                        obs.store(*b, Ordering::Release);
                        if spec.clear_on_exit {
                            *b &= !0b11;
                        }
                    }
                }
            })
        };

        let setter2 = {
            let bits = Arc::clone(&bits);
            let waiters = Arc::clone(&waiters);
            thread::spawn(move || {
                let mut b = bits.lock().unwrap();
                *b |= 0b10;
                let mut list = waiters.lock().unwrap();
                if (*b & 0b11) == 0b11 {
                    if let Some((idx, _)) = list
                        .iter()
                        .enumerate()
                        .max_by_key(|(_, (spec, _))| spec.priority)
                    {
                        let (spec, obs) = list.remove(idx);
                        obs.store(*b, Ordering::Release);
                        if spec.clear_on_exit {
                            *b &= !0b11;
                        }
                    }
                }
            })
        };

        setter1.join().unwrap();
        setter2.join().unwrap();

        assert_eq!(
            high_obs.load(Ordering::Acquire),
            0b11,
            "higher-priority clear_on_exit waiter must always claim the event bits first"
        );
        assert_eq!(
            low_obs.load(Ordering::Acquire),
            0,
            "lower-priority waiter must not steal cleared bits"
        );
        assert_eq!(*bits.lock().unwrap(), 0);
    });
}

#[test]
fn loom_task_notification_concurrent_notify_and_wait_never_loses_signal() {
    loom::model(|| {
        let state = Arc::new(Mutex::new((0u32, false, false))); // (value, pending, waiter_registered)
        let observed = Arc::new(AtomicU32::new(0));
        let wakes = Arc::new(AtomicUsize::new(0));

        let waiter = {
            let state = Arc::clone(&state);
            let observed = Arc::clone(&observed);
            thread::spawn(move || {
                let mut guard = state.lock().unwrap();
                if guard.1 {
                    observed.store(guard.0, Ordering::Release);
                    guard.1 = false;
                } else {
                    guard.2 = true;
                }
            })
        };

        let notifier = {
            let state = Arc::clone(&state);
            let wakes = Arc::clone(&wakes);
            thread::spawn(move || {
                let mut guard = state.lock().unwrap();
                guard.0 |= 0x5A;
                guard.1 = true;
                if guard.2 {
                    guard.2 = false;
                    wakes.fetch_add(1, Ordering::Release);
                }
            })
        };

        waiter.join().unwrap();
        notifier.join().unwrap();

        let guard = state.lock().unwrap();
        let consumed_directly = observed.load(Ordering::Acquire) == 0x5A;
        let woken_after_register = wakes.load(Ordering::Acquire) == 1 && guard.1 && guard.0 == 0x5A;
        assert!(
            consumed_directly || woken_after_register,
            "notification must be either consumed immediately or wake the registered waiter"
        );
    });
}
