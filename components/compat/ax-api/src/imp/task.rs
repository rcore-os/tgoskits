#[track_caller]
pub fn ax_sleep_until(deadline: crate::time::AxTimeValue) -> crate::ApiResult<bool> {
    let deadline = u64::try_from(deadline.as_nanos())
        .ok()
        .and_then(ax_runtime::task::time::MonotonicDeadline::from_nanos)
        .ok_or(crate::ApiError::InvalidInput)?;
    Ok(ax_runtime::task::thread::current::try_sleep_until(
        deadline,
    )?)
}

#[track_caller]
pub fn ax_yield_now() {
    if let Err(error) = ax_runtime::task::thread::current::yield_current_cpu() {
        panic!("ax_yield_now failed at a scheduler safe point: {error}");
    }
}

#[track_caller]
pub fn ax_exit(exit_code: i32) -> ! {
    ax_runtime::thread::exit_current(exit_code);
}

cfg_task! {
    use core::time::Duration;
    pub use ax_runtime::task::sched::{RtPriority, SchedulePolicy};
    use ax_runtime::task::sched::{CpuId, CpuSet};

    /// A handle to a task.
    pub struct AxTaskHandle {
        inner: ax_runtime::task::thread::ThreadHandle,
        id: u64,
    }

    impl AxTaskHandle {
        /// Returns the task ID.
        pub fn id(&self) -> u64 {
            self.id
        }
    }

    /// A mask to specify the CPU affinity.
    pub type AxCpuMask = ax_cpumask::CpuMask<{ ax_runtime::CPU_CAPACITY }>;

    /// A handle to a wait queue.
    ///
    /// A wait queue is used to store sleeping tasks waiting for a certain event
    /// to happen.
    pub struct AxWaitQueueHandle(ax_runtime::task::sync::WaitQueue);

    impl AxWaitQueueHandle {
        /// Creates a new empty wait queue.
        pub const fn new() -> Self {
            Self(ax_runtime::task::sync::WaitQueue::new())
        }
    }

    impl Default for AxWaitQueueHandle {
        fn default() -> Self {
            Self::new()
        }
    }

    pub fn ax_current_task_id() -> u64 {
        ax_runtime::task::thread::current::current_thread_id()
            .unwrap_or_else(|error| panic!("current task is unavailable: {error}"))
            .as_u64()
    }

    pub fn ax_spawn<F>(f: F, name: alloc::string::String, stack_size: usize) -> AxTaskHandle
    where
        F: FnOnce() + Send + 'static,
    {
        ax_spawn_with_policy(f, name, stack_size, SchedulePolicy::default(), None)
            .unwrap_or_else(|error| panic!("failed to spawn task: {error}"))
    }

    pub fn ax_spawn_with_policy<F>(
        f: F,
        name: alloc::string::String,
        stack_size: usize,
        policy: SchedulePolicy,
        affinity: Option<AxCpuMask>,
    ) -> crate::ApiResult<AxTaskHandle>
    where
        F: FnOnce() + Send + 'static,
    {
        check_app_policy(policy)?;
        let mut builder = ax_runtime::thread::builder(name)
            .stack_size(stack_size)
            .policy(policy);
        if let Some(mask) = affinity {
            builder = builder.affinity(task_affinity(mask)?);
        }
        let inner = builder.spawn(f)?;
        Ok(AxTaskHandle {
            id: inner.id().as_u64(),
            inner,
        })
    }

    #[track_caller]
    pub fn ax_wait_for_exit(task: AxTaskHandle) -> i32 {
        (task.inner).join()
            .unwrap_or_else(|error| panic!("failed to join task: {error}"))
    }

    pub fn ax_set_current_priority(prio: isize) -> crate::ApiResult {
        use ax_runtime::task::thread::SetPriorityError;

        let thread = task_result(
            ax_runtime::task::thread::current::current_thread_handle(),
            "read current task handle",
        )?;
        match thread.set_priority(prio) {
            Ok(()) => Ok(()),
            Err(SetPriorityError::OutOfRange) => Err(crate::ApiError::InvalidInput),
            Err(SetPriorityError::Unsupported) => Err(crate::ApiError::OperationNotSupported),
            Err(SetPriorityError::Task(error)) => task_result(Err(error), "set current task priority"),
        }
    }

    fn check_app_policy(policy: SchedulePolicy) -> crate::ApiResult {
        if policy == SchedulePolicy::KernelStop {
            return Err(crate::ApiError::OperationNotSupported);
        }
        Ok(())
    }

    pub fn ax_set_current_policy(policy: SchedulePolicy) -> crate::ApiResult {
        check_app_policy(policy)?;
        let thread = task_result(
            ax_runtime::task::thread::current::current_thread_handle(),
            "read current task handle",
        )?;
        task_result(thread.set_policy(policy), "set current task policy")
    }

    #[track_caller]
    pub fn ax_set_current_affinity(cpumask: AxCpuMask) -> crate::ApiResult {
        let affinity = task_affinity(cpumask)?;
        task_result(
            ax_runtime::task::thread::current::set_current_thread_affinity(affinity),
            "set current task affinity",
        )
    }

    #[track_caller]
    pub fn ax_wait_queue_wait(wq: &AxWaitQueueHandle, timeout: Option<Duration>) -> bool {
        if let Some(dur) = timeout {
            return wq.0.wait_timeout(dur);
        }

        wq.0.wait();
        false
    }

    #[track_caller]
    pub fn ax_wait_queue_wait_until(
        wq: &AxWaitQueueHandle,
        until_condition: impl Fn() -> bool,
        timeout: Option<Duration>,
    ) -> bool {
        if let Some(dur) = timeout {
            return wq.0.wait_timeout_until(dur, until_condition);
        }

        wq.0.wait_until(until_condition);
        false
    }

    /// Blocks until `until_condition` becomes true or the absolute monotonic
    /// `deadline` elapses.
    ///
    /// Returns `true` only when the deadline wins.
    #[track_caller]
    pub fn ax_wait_queue_wait_until_deadline(
        wq: &AxWaitQueueHandle,
        deadline: Duration,
        until_condition: impl Fn() -> bool,
    ) -> bool {
        wq.0.wait_until_deadline(
            u64::try_from(deadline.as_nanos())
                .ok()
                .and_then(ax_runtime::task::time::MonotonicDeadline::from_nanos)
                .expect("wait deadline exceeds the kernel monotonic time domain"),
            until_condition,
        )
    }

    /// Maximum requeue-retry attempts per [`ax_wait_queue_wake`] call. A
    /// waiter that stays unplaceable beyond the bound remains queued and is
    /// delivered by a later wake or its own deadline; the bound keeps every
    /// one-shot producer call terminating while no scheduler-ready CPU is
    /// reachable.
    const MAX_REQUEUED_WAKE_RETRIES: u32 = 8;

    /// Shared delivery loop behind [`ax_wait_queue_wake`]: wakes up to `count`
    /// waiters (or all when `count` is `u32::MAX`) through one-shot `wake_one`
    /// notifications, retrying a requeued waiter with the pipe wake pattern
    /// (retry once immediately, then `yield_now` between retries) for at most
    /// [`MAX_REQUEUED_WAKE_RETRIES`] attempts per call.
    pub(crate) fn wake_from(
        count: u32,
        mut wake_one: impl FnMut() -> ax_runtime::task::sync::NotifyOneOutcome,
        mut yield_now: impl FnMut(),
    ) -> usize {
        use ax_runtime::task::sync::NotifyOneOutcome;

        let mut woken = 0;
        // A requeued waiter is still queued: retry the one-shot wake before
        // yielding (the pipe wake pattern) instead of reading the outcome as
        // an empty queue and stranding the waiter until its deadline.
        let mut retried = false;
        let mut retries_left = MAX_REQUEUED_WAKE_RETRIES;
        if count == u32::MAX {
            loop {
                match wake_one() {
                    NotifyOneOutcome::Delivered => {
                        woken += 1;
                        retried = false;
                    }
                    NotifyOneOutcome::Empty => break,
                    NotifyOneOutcome::RequeuedUnavailable => {
                        if retries_left == 0 {
                            break;
                        }
                        retries_left -= 1;
                        if retried {
                            yield_now();
                        }
                        retried = true;
                    }
                }
            }
        } else {
            for _ in 0..count {
                loop {
                    match wake_one() {
                        NotifyOneOutcome::Delivered => {
                            woken += 1;
                            retried = false;
                            break;
                        }
                        NotifyOneOutcome::Empty => return woken,
                        NotifyOneOutcome::RequeuedUnavailable => {
                            if retries_left == 0 {
                                return woken;
                            }
                            retries_left -= 1;
                            if retried {
                                yield_now();
                            }
                            retried = true;
                        }
                    }
                }
            }
        }
        woken
    }

    /// Wakes up to `count` waiters, or all waiters when `count` is `u32::MAX`.
    ///
    /// Returns the number of waiters successfully woken.
    pub fn ax_wait_queue_wake(wq: &AxWaitQueueHandle, count: u32) -> usize {
        wake_from(count, || wq.0.notify_one_outcome(), ax_yield_now)
    }

    fn task_result<T>(
        result: Result<T, ax_runtime::task::thread::TaskError>,
        operation: &'static str,
    ) -> crate::ApiResult<T> {
        result.map_err(|error| {
            ax_log::warn!("{operation} failed: {error}");
            error.into()
        })
    }

    fn task_affinity(cpumask: AxCpuMask) -> crate::ApiResult<CpuSet> {
        let topology_len = task_result(
            ax_runtime::task::sched::cpu_topology_len(),
            "read task CPU topology",
        )?;
        cpu_set_from_mask(cpumask, topology_len)
    }

    fn cpu_set_from_mask(cpumask: AxCpuMask, topology_len: usize) -> crate::ApiResult<CpuSet> {
        if cpumask.is_empty() {
            return Err(crate::ApiError::InvalidInput);
        }
        let mut affinity = CpuSet::empty(topology_len);
        for cpu_index in &cpumask {
            let cpu_index =
                u32::try_from(cpu_index).map_err(|_| crate::ApiError::InvalidInput)?;
            if !affinity.insert(CpuId::new(cpu_index)) {
                return Err(crate::ApiError::InvalidInput);
            }
        }
        Ok(affinity)
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn wake_from_retries_requeued_outcomes_until_delivery() {
            use ax_runtime::task::sync::NotifyOneOutcome;

            let scripted = [
                NotifyOneOutcome::RequeuedUnavailable,
                NotifyOneOutcome::RequeuedUnavailable,
                NotifyOneOutcome::Delivered,
                NotifyOneOutcome::RequeuedUnavailable,
                NotifyOneOutcome::Delivered,
            ];
            let mut calls = 0usize;
            let mut yields = 0usize;
            let woken = super::wake_from(
                2,
                || {
                    let outcome = scripted[calls];
                    calls += 1;
                    outcome
                },
                || yields += 1,
            );
            assert_eq!(woken, 2);
            assert_eq!(calls, 5);
            assert_eq!(yields, 1);
        }

        #[test]
        fn wake_from_bounds_retries_on_persistent_requeue() {
            use ax_runtime::task::sync::NotifyOneOutcome;

            let mut calls = 0usize;
            let woken = super::wake_from(
                u32::MAX,
                || {
                    calls += 1;
                    assert!(
                        calls <= super::MAX_REQUEUED_WAKE_RETRIES as usize + 2,
                        "the requeue retry loop must stay bounded"
                    );
                    NotifyOneOutcome::RequeuedUnavailable
                },
                || {},
            );
            assert_eq!(woken, 0);
            assert!(calls <= super::MAX_REQUEUED_WAKE_RETRIES as usize + 1);
        }

        use super::*;

        #[test]
        fn cpu_mask_conversion_preserves_allowed_cpu() {
            let affinity = cpu_set_from_mask(AxCpuMask::one_shot(0), 1).unwrap();

            assert!(affinity.contains(CpuId::new(0)));
        }

        #[test]
        fn cpu_mask_conversion_rejects_empty_mask() {
            assert_eq!(
                cpu_set_from_mask(AxCpuMask::new(), 1),
                Err(crate::ApiError::InvalidInput)
            );
        }

        #[test]
        fn cpu_mask_conversion_rejects_cpu_outside_topology() {
            assert_eq!(
                cpu_set_from_mask(AxCpuMask::one_shot(0), 0),
                Err(crate::ApiError::InvalidInput)
            );
        }

        #[test]
        fn pi_chain_limit_maps_to_bad_state() {
            assert_eq!(
                ax_io::IoError::from(crate::ApiError::from(
                    ax_runtime::task::thread::TaskError::PiChainLimit { limit: 8 }
                )),
                ax_io::IoError::BadState
            );
        }

        #[test]
        fn thread_capacity_maps_to_linux_eagain() {
            assert_eq!(
                ax_io::IoError::from(crate::ApiError::from(
                    ax_runtime::task::thread::TaskError::ThreadCapacity
                )),
                ax_io::IoError::WouldBlock
            );
        }
    }

}
