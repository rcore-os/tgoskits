//! Deterministic cross-CPU interleavings between successive parks and wake publication.

use core::{
    hint::spin_loop,
    sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    time::Duration,
};

use crate::{
    runtime::{lock::PreemptScope, task_runtime},
    thread::ThreadId,
};

const IDLE: u8 = 0;
const ARMED: u8 = 1;
const REGISTERED: u8 = 2;
const PUBLISHER_HELD: u8 = 3;
const RELEASED: u8 = 4;
const TIMED_OUT: u8 = 5;
const SOFT_DEADLINE_ARMED: u8 = 6;
const PUBLISHED: u8 = 7;
const IRQ_ARMED: u8 = 8;
const IRQ_RELEASED_IN_TASK: u8 = 9;
const IRQ_RELEASED_EARLY: u8 = 10;

static RECEIVER: AtomicU64 = AtomicU64::new(0);
static PHASE: AtomicU8 = AtomicU8::new(IDLE);
static HOLD_IRQ_RETURN: AtomicBool = AtomicBool::new(false);

/// Single-use fault-injection gate for a cross-CPU park wake test.
pub struct ParkWakeGate(());

impl ParkWakeGate {
    /// Stops this receiver before committing its next wait queue park.
    pub fn for_wait_queue(receiver: ThreadId) -> Self {
        Self::arm(receiver, ARMED)
    }

    /// Stops the soft timer worker after completing this receiver's timeout.
    pub fn for_soft_deadline(receiver: ThreadId) -> Self {
        Self::arm(receiver, SOFT_DEADLINE_ARMED)
    }

    /// Holds the selected notifier after its scheduler wake but before it
    /// releases the busy claim on this receiver's IRQ registration.
    pub fn for_irq_notification(receiver: ThreadId) -> Self {
        Self::arm(receiver, IRQ_ARMED)
    }

    /// Let the notifier publish completion but not return to the IRQ owner.
    pub fn release_to_irq_return(&self) {
        HOLD_IRQ_RETURN.store(true, Ordering::Release);
        self.release_publisher();
    }

    /// Release the second gate after observing the task-side destructor.
    pub fn finish_irq_return(&self) {
        assert!(
            HOLD_IRQ_RETURN.swap(false, Ordering::AcqRel),
            "IRQ return gate expired"
        );
    }

    /// True only after the selected registration was destroyed in task
    /// context and after the notifier was released.
    pub fn irq_reclaimed_in_task(&self) -> bool {
        PHASE.load(Ordering::Acquire) == IRQ_RELEASED_IN_TASK
    }

    fn arm(receiver: ThreadId, phase: u8) -> Self {
        RECEIVER
            .compare_exchange(0, receiver.as_u64(), Ordering::AcqRel, Ordering::Acquire)
            .expect("another park wake probe is running");
        PHASE.store(phase, Ordering::Release);
        Self(())
    }

    /// The original attempt is registered and the receiver has not committed it.
    pub fn receiver_registered(&self) -> bool {
        PHASE.load(Ordering::Acquire) == REGISTERED
    }

    /// The old publisher is paused just before calling the scheduler.
    pub fn publisher_held(&self) -> bool {
        PHASE.load(Ordering::Acquire) == PUBLISHER_HELD
    }

    /// The delayed timer publisher has returned from the scheduler wake.
    pub fn timer_publish_completed(&self) -> bool {
        PHASE.load(Ordering::Acquire) == PUBLISHED
    }

    /// Releases the old publisher after the receiver prepares the next park.
    pub fn release_publisher(&self) {
        PHASE
            .compare_exchange(
                PUBLISHER_HELD,
                RELEASED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .expect("old wake publisher was not held at the gate");
    }
}

impl Drop for ParkWakeGate {
    fn drop(&mut self) {
        HOLD_IRQ_RETURN.store(false, Ordering::Release);
        PHASE.store(IDLE, Ordering::Release);
        RECEIVER.store(0, Ordering::Release);
    }
}

pub(crate) fn receiver_registered(receiver: ThreadId) {
    if RECEIVER.load(Ordering::Acquire) == receiver.as_u64() {
        let _preempt = PreemptScope::enter();
        pause(ARMED, REGISTERED);
    }
}

pub(crate) fn before_publish(receiver: ThreadId) {
    if RECEIVER.load(Ordering::Acquire) == receiver.as_u64() {
        pause(REGISTERED, PUBLISHER_HELD);
    }
}

pub(crate) fn before_irq_completion(receiver: ThreadId) {
    if RECEIVER.load(Ordering::Acquire) == receiver.as_u64() {
        pause(IRQ_ARMED, PUBLISHER_HELD);
    }
}

pub(crate) fn after_irq_completion(receiver: ThreadId) {
    if RECEIVER.load(Ordering::Acquire) != receiver.as_u64()
        || !HOLD_IRQ_RETURN.load(Ordering::Acquire)
    {
        return;
    }
    let deadline = task_runtime::monotonic_now().deadline_after(Duration::from_secs(2));
    while HOLD_IRQ_RETURN.load(Ordering::Acquire) {
        if task_runtime::monotonic_now().reached(deadline) {
            HOLD_IRQ_RETURN.store(false, Ordering::Release);
            break;
        }
        spin_loop();
    }
}

pub(crate) fn irq_registration_dropped(receiver: ThreadId) {
    if RECEIVER.load(Ordering::Acquire) == receiver.as_u64() {
        let phase = PHASE.load(Ordering::Acquire);
        if phase == PUBLISHER_HELD || phase == RELEASED {
            let released = if phase == RELEASED && !task_runtime::in_hard_irq() {
                IRQ_RELEASED_IN_TASK
            } else {
                IRQ_RELEASED_EARLY
            };
            PHASE.store(released, Ordering::Release);
        }
    }
}

pub(crate) fn before_soft_deadline_publish(receiver: ThreadId) -> bool {
    RECEIVER.load(Ordering::Acquire) == receiver.as_u64()
        && pause(SOFT_DEADLINE_ARMED, PUBLISHER_HELD)
}

pub(crate) fn after_soft_deadline_publish() {
    let _ = PHASE.compare_exchange(RELEASED, PUBLISHED, Ordering::AcqRel, Ordering::Acquire);
}

fn pause(from: u8, held: u8) -> bool {
    if PHASE
        .compare_exchange(from, held, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return false;
    }
    let deadline = task_runtime::monotonic_now().deadline_after(Duration::from_secs(2));
    while PHASE.load(Ordering::Acquire) == held {
        if task_runtime::monotonic_now().reached(deadline) {
            let _ = PHASE.compare_exchange(held, TIMED_OUT, Ordering::AcqRel, Ordering::Acquire);
            break;
        }
        spin_loop();
    }
    true
}
