//! A private two-task RR queue. Never installs a system scheduler.
#![cfg_attr(not(test), no_std, no_main)]
#![feature(allocator_ext)]

extern crate alloc;
#[cfg(not(test))]
mod runtime;

use alloc::sync::Arc;

use ax_sched::{BaseScheduler, RRScheduler, RRTask};

#[cfg(not(test))]
const ABI: [u8; 8] = *b"AXRR0001";
type State = RRScheduler<u32, 2>;

fn probe(queue: &mut State, first: u32, second: u32) -> Option<u64> {
    queue.init();
    for id in [first, second] {
        queue.add_task(Arc::try_new(RRTask::new(id)).ok()?);
    }
    let current = queue.pick_next_task()?;
    if queue.task_tick(&current) || !queue.task_tick(&current) {
        return None;
    }
    let selected = u64::from(*current.inner());
    queue.put_prev_task(current, true);
    let next = queue.pick_next_task()?;
    let rotated = u64::from(*next.inner());
    queue.put_prev_task(next, false);
    (queue.len() == 2).then_some((selected << 32) | rotated)
}

#[test]
fn task_ids_rotate_in_insertion_order() {
    let mut queue = State::new();
    assert_eq!(probe(&mut queue, 73, 12), Some(73 << 32 | 12));
    assert_eq!(queue.len(), 2);
}
