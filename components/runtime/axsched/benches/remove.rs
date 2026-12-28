//! Reverse removal from a populated run queue, excluding queue construction.
use std::{sync::Arc, time::Instant};

use ax_sched::{BaseScheduler, CFSTask, CFScheduler, FifoScheduler, FifoTask, RRScheduler, RRTask};

fn measure<T>(mut scheduler: impl BaseScheduler<SchedItem = Arc<T>>, task: impl Fn(usize) -> T) {
    let tasks: Vec<_> = (0..10_000).map(|id| Arc::new(task(id))).collect();
    for task in &tasks {
        scheduler.add_task(task.clone());
    }
    let start = Instant::now();
    for task in tasks.iter().rev() {
        let removed = scheduler.remove_task(task).unwrap();
        assert!(Arc::ptr_eq(&removed, task));
    }
    let elapsed = start.elapsed();
    assert!(scheduler.pick_next_task().is_none());
    println!(
        "{}: {:?}/task",
        std::any::type_name_of_val(&scheduler),
        elapsed / tasks.len() as u32
    );
}

fn main() {
    measure(FifoScheduler::new(), FifoTask::new);
    measure(RRScheduler::<usize, 5>::new(), RRTask::new);
    measure(CFScheduler::new(), CFSTask::new);
}
