use alloc::{string::String, sync::Arc, vec::Vec};
use core::{
    sync::atomic::{AtomicBool, Ordering as AtomicOrdering},
    time::Duration,
};

use ax_runtime::hal::time::monotonic_time;
use ax_std::os::arceos::{
    task as scheduler,
    task::thread::{ThreadState, current::CurrentParkStart},
};

use super::super::WAIT_IDLE;
use crate::{
    mm::{MmHandle, copy_from_kernel, new_user_aspace_empty},
    namespace::NsProxy,
    sync::{Mutex, RawSpinLock},
    task::{
        PidReservation, PidReservationKind, Process, ProcessData, ProcessDataInit, ProcessImage,
        ROOT_PID_NS, StagedUserTask, Tgid, Thread, Tid, TidNumber, UserTaskRef,
        UserThreadOptions, current_user_task, prepare_user_thread, sleep, yield_now,
    },
};

pub(super) struct StagedUserWorker<T> {
    reservation: PidReservation,
    staged: StagedUserTask,
    entering_wait: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    outcome: Arc<RawSpinLock<Option<T>>>,
}

pub(super) struct ActiveUserWorker<T> {
    reservation: PidReservation,
    task: UserTaskRef,
    entering_wait: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    outcome: Arc<RawSpinLock<Option<T>>>,
}

fn create_test_user_thread() -> (PidReservation, Thread) {
    let reservation = PidReservation::reserve(&ROOT_PID_NS, PidReservationKind::ProcessLeader)
        .expect("futex axtest must reserve a test identity");
    let identity = reservation.identity();
    let tid = identity
        .acquire_role::<Tid>()
        .expect("futex axtest must reserve a TID");
    let tgid = identity
        .acquire_role::<Tgid>()
        .expect("futex axtest must reserve a TGID");
    let mut aspace = new_user_aspace_empty().expect("test MM must be allocated");
    copy_from_kernel(&mut aspace).expect("test MM must retain kernel mappings");
    let mm = MmHandle::from_arc(Arc::new(Mutex::new(aspace)))
        .expect("test MM identity must be unique");
    let parent = TidNumber::from(identity.root_number());
    let process = ProcessData::new(
        Process::new_for_axtest(identity.clone()),
        identity.clone(),
        tgid,
        ProcessDataInit::new(
            ProcessImage::new(
                String::new(),
                Arc::new(Vec::new()),
                Arc::new(Vec::new()),
                Vec::new(),
                String::from("/"),
                String::from("/"),
            ),
            mm,
            Arc::default(),
            NsProxy::new_root(),
            None,
            parent,
        ),
    );
    let thread = Thread::new(
        identity,
        tid,
        process,
        None,
        Default::default(),
        scope_local::Scope::new(),
    )
    .expect("futex axtest must create a test thread");
    (reservation, thread)
}

pub(super) fn spawn_staged_user_task<T, F>(name: &str, entry: F) -> StagedUserWorker<T>
where
    T: Send + 'static,
    F: FnOnce(UserTaskRef, Arc<AtomicBool>) -> T + Send + 'static,
{
    let (reservation, thread) = create_test_user_thread();
    let entering_wait = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    let outcome = Arc::new(RawSpinLock::new(None));

    let entering_child = Arc::clone(&entering_wait);
    let done_child = Arc::clone(&done);
    let outcome_child = Arc::clone(&outcome);

    let staged = prepare_user_thread(
        move || {
            let task = current_user_task();
            let value = entry(task, entering_child);
            *outcome_child.lock() = Some(value);
            done_child.store(true, AtomicOrdering::Release);
        },
        thread,
        UserThreadOptions::new(name).expect("futex axtest must create a task name"),
    )
    .expect("futex axtest must prepare a task")
    .stage()
    .expect("futex axtest must stage a task");

    StagedUserWorker {
        reservation,
        staged,
        entering_wait,
        done,
        outcome,
    }
}

impl<T> StagedUserWorker<T> {
    pub(super) fn activate(self) -> ActiveUserWorker<T> {
        ActiveUserWorker {
            reservation: self.reservation,
            task: self.staged.activate(),
            entering_wait: self.entering_wait,
            done: self.done,
            outcome: self.outcome,
        }
    }
}

impl<T> ActiveUserWorker<T> {
    pub(super) fn state(&self) -> ThreadState {
        self.task.state()
    }

    pub(super) fn is_done_or_exited(&self) -> bool {
        self.done.load(AtomicOrdering::Acquire) || self.task.state() == ThreadState::Exited
    }

    pub(super) fn wake_scheduler_only(&self) {
        let _ = self.task.wake_handle().wake();
    }

    pub(super) fn wait_first_blocked(&self, timeout: Duration) -> bool {
        let deadline = monotonic_time().saturating_add(timeout);
        let mut spins: usize = 0;
        while !self.done.load(AtomicOrdering::Acquire) {
            let state = self.task.state();
            if self.entering_wait.load(AtomicOrdering::Acquire) && state == ThreadState::Blocked {
                return true;
            }
            if state == ThreadState::Exited || monotonic_time() >= deadline {
                return false;
            }
            spins = spins.saturating_add(1);
            if spins <= 64 || (spins & 15) != 0 {
                yield_now();
            } else {
                sleep(Duration::from_millis(1));
            }
        }
        false
    }

    pub(super) fn finish_bounded(
        self,
        timeout: Duration,
        stage: &str,
        diagnostics: impl FnOnce() -> String,
        release_resources: impl FnOnce(),
    ) -> T {
        let finish_deadline = monotonic_time().saturating_add(timeout);
        let mut timed_out = false;
        while !self.done.load(AtomicOrdering::Acquire) {
            if self.task.state() == ThreadState::Exited {
                break;
            }
            if monotonic_time() >= finish_deadline {
                timed_out = true;
                break;
            }
            sleep(Duration::from_millis(1));
        }

        if timed_out {
            // Read only lock-free atomic fields before releasing caller locks.
            let observed_state = self.task.state();
            let wait_state = self.task.as_thread().wait_state();
            let wait_phase = wait_state.phase.load(AtomicOrdering::Acquire);
            let wait_gen = wait_state.generation.load(AtomicOrdering::Acquire);
            let extra = diagnostics();

            release_resources();

            for _ in 0..16 {
                if self.task.state() == ThreadState::Exited {
                    break;
                }
                self.task.interrupt();
                let _ = self.task.wake_handle().wake();
                sleep(Duration::from_millis(5));
            }

            let exit_deadline = monotonic_time().saturating_add(Duration::from_secs(2));
            while self.task.state() != ThreadState::Exited && monotonic_time() < exit_deadline {
                sleep(Duration::from_millis(2));
            }

            if self.task.state() == ThreadState::Exited {
                let _ = self.task.join();
                drop(self.reservation);
                panic!(
                    "user worker timed out at stage `{stage}` (recovered after timeout): \
                     state={observed_state:?}, wait_phase={wait_phase}, wait_gen={wait_gen}, {extra}"
                );
            }

            panic!(
                "AXTEST_SUITE_FAIL: unrecoverable stranded worker at stage `{stage}`: \
                 initial_state={observed_state:?}, final_state={:?}, \
                 wait_phase={wait_phase}, wait_gen={wait_gen}, {extra}",
                self.task.state()
            );
        }

        release_resources();

        let exit_deadline = monotonic_time().saturating_add(Duration::from_secs(2));
        let mut exit_spins: usize = 0;
        while self.task.state() != ThreadState::Exited && monotonic_time() < exit_deadline {
            exit_spins = exit_spins.saturating_add(1);
            if exit_spins <= 32 {
                yield_now();
            } else {
                sleep(Duration::from_millis(1));
            }
        }

        if self.task.state() != ThreadState::Exited {
            let wait_state = self.task.as_thread().wait_state();
            let wait_phase = wait_state.phase.load(AtomicOrdering::Acquire);
            let wait_gen = wait_state.generation.load(AtomicOrdering::Acquire);
            let extra = diagnostics();
            panic!(
                "AXTEST_SUITE_FAIL: worker finished body at stage `{stage}` without reaching \
                 ThreadState::Exited: state={:?}, wait_phase={wait_phase}, wait_gen={wait_gen}, {extra}",
                self.task.state()
            );
        }

        let _ = self.task.join();
        drop(self.reservation);

        self.outcome
            .lock()
            .take()
            .unwrap_or_else(|| panic!("worker at stage `{stage}` exited without recording outcome"))
    }
}

pub(super) fn run_user_task_bounded<T, F>(name: &str, timeout: Duration, entry: F) -> T
where
    T: Send + 'static,
    F: FnOnce(UserTaskRef, Arc<AtomicBool>) -> T + Send + 'static,
{
    let worker = spawn_staged_user_task(name, entry).activate();
    worker.finish_bounded(timeout, name, || String::from("simple bounded run"), || {})
}

pub(super) fn inject_pending_interrupt_without_park_notification(task: &UserTaskRef) {
    task.interrupt();
    let start = scheduler::thread::current::begin_current_park();
    assert!(
        matches!(start, Ok(CurrentParkStart::Notified)),
        "expected sticky park notification after UserTaskRef::interrupt",
    );
    assert!(
        task.interrupted(),
        "pending interrupt must remain live after park notification consumption",
    );
}

pub(super) fn wait_state_is_clean_and_reusable(task: &UserTaskRef) -> bool {
    let state = task.as_thread().wait_state();
    if state.phase.load(AtomicOrdering::Acquire) != WAIT_IDLE {
        return false;
    }
    let Ok(generation) = state.begin(None) else {
        return false;
    };
    if !state.mark_cancelled(generation) {
        return false;
    }
    state.finish(generation);
    state.phase.load(AtomicOrdering::Acquire) == WAIT_IDLE
}
