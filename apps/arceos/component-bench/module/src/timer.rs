//! Feed explicit time values to the real list. No clock or interrupt source.
#![cfg_attr(not(test), no_std, no_main)]

#[cfg(not(test))]
mod runtime;

use core::{
    hint::black_box,
    sync::atomic::{AtomicU64, Ordering},
};

use ax_timer_list::{TimeValue, TimerEvent, TimerList};

#[cfg(not(test))]
const ABI: [u8; 8] = *b"AXTL0001";
type State = TimerList<Event>;

static FIRED: AtomicU64 = AtomicU64::new(0);
struct Event(u32);

impl TimerEvent for Event {
    fn callback(self, now: TimeValue) {
        if now == deadline(self.0) {
            let previous = FIRED.load(Ordering::Relaxed);
            FIRED.store((previous << 32) | u64::from(self.0), Ordering::Relaxed);
        }
    }
}

fn deadline(id: u32) -> TimeValue {
    TimeValue::from_micros(u64::from(id))
}

fn probe(list: &mut State, first: u32, second: u32) -> Option<u64> {
    if first == 0 || first >= second {
        return None;
    }
    FIRED.store(0, Ordering::Relaxed);
    // Reverse insertion order so a FIFO cannot pass this check.
    for id in [second, first] {
        list.set(deadline(id), Event(id));
    }
    for id in [first, second] {
        let now = deadline(id);
        let before = black_box(now - TimeValue::from_nanos(1));
        if list.next_deadline()? != now || list.expire_one(before).is_some() {
            return None;
        }
        let (expired, event) = list.expire_one(black_box(now))?;
        if expired != now || event.0 != id {
            return None;
        }
        event.callback(now);
    }
    list.is_empty().then(|| FIRED.load(Ordering::Relaxed))
}

#[test]
fn deadlines_are_distinct_and_callbacks_run_earliest_first() {
    let mut list = State::new();
    assert_eq!(probe(&mut list, 10, 10), None);
    assert_eq!(probe(&mut list, 1, 2), Some(1 << 32 | 2));
    assert!(list.is_empty());
    assert_eq!(probe(&mut list, 3, 17), Some(3 << 32 | 17));
}
