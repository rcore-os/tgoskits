//! The host unit binary links destructor paths that reference the OS ABI.
//! Fail on any attempt to use that ABI. Real context switches, clocks and
//! interrupts are exercised by the kernel tests.

use super::*;

struct NoRuntime;

macro_rules! reject_runtime_calls {
    ($( $( [ $safety:ident ] )? fn $name:ident($($arg:ident: $ty:ty),* $(,)?) $(-> $ret:ty)?; )*) => {
        task_runtime::impl_trait! {
            impl TaskRuntime for NoRuntime {
                $( $($safety)? fn $name($($arg: $ty),*) $(-> $ret)? {
                    panic!(concat!("host test called TaskRuntime::", stringify!($name)))
                } )*
            }
        }
    };
}

reject_runtime_calls! {
    [unsafe] fn task_system_handle() -> TaskSystemHandle;
    [unsafe] fn current_cpu_owner_handles() -> CurrentCpuOwnerHandles;
    [unsafe] fn current_cpu_remote_handle() -> CpuRemoteHandle;
    fn current_thread_identity() -> ThreadIdentityV1;
    fn current_thread_publication() -> CurrentThreadPublication;
    fn current_preemption_pending() -> bool;
    [unsafe] fn cpu_remote_handle(_cpu: RuntimeCpuId) -> CpuRemoteHandle;
    [unsafe] fn current_cpu_id() -> RuntimeCpuId;
    fn prepare_cpu_online(_cpu: RuntimeCpuId) -> RuntimeStatus;
    fn prepare_cpu_offline(_cpu: RuntimeCpuId) -> RuntimeStatus;
    fn local_irq_save_and_disable() -> LocalIrqState;
    [unsafe] fn local_irq_restore(_state: LocalIrqState);
    fn irq_guard_enter() -> IrqGuardToken;
    [unsafe] fn irq_guard_exit(_token: IrqGuardToken);
    fn preempt_guard_enter() -> PreemptGuardToken;
    [unsafe] fn preempt_guard_exit(_token: PreemptGuardToken);
    [unsafe] fn preempt_guard_exit_irq_return(_token: PreemptGuardToken);
    fn hardirq_enter();
    fn hardirq_exit();
    fn publish_local_scheduler_work() -> bool;
    fn finish_context_switch_tail() -> bool;
    fn finish_initial_context_switch();
    fn scheduler_frame_guard_enter( _origin: RuntimeScheduleOrigin, _entry: RuntimeSchedulerEntry, ) -> RuntimeSchedulerFrameEnterResult;
    fn scheduler_frame_guard_exit( _return_to: RuntimeSchedulerReturn, _needs_reschedule: bool, ) -> bool;
    fn in_hard_irq() -> bool;
    fn validate_schedule_context(_origin: RuntimeScheduleOrigin) -> RuntimeStatus;
    fn validate_owner_cpu_context() -> RuntimeStatus;
    fn monotonic_now() -> MonotonicInstant;
    fn rq_clock_sample() -> RqClockSample;
    fn publish_scheduler_deadline(_update: SchedulerDeadlineUpdate);
    fn publish_scheduler_runtime_deadline(_update: SchedulerRuntimeDeadline);
    fn notify_scheduler_cpu(_cpu: RuntimeCpuId) -> RuntimeStatus;
    fn idle_exit_restart_scheduler_tick();
    fn wait_for_interrupt();
    fn allocate_stack(_request: StackRequest) -> RuntimeHandleResult;
    fn deallocate_stack(_stack: StackHandle);
    fn allocate_kernel_tls() -> RuntimeHandleResult;
    fn deallocate_tls(_tls: TlsHandle);
    fn create_kernel_context(_request: KernelContextRequest) -> RuntimeHandleResult;
    fn create_user_context(_request: UserContextRequest) -> RuntimeHandleResult;
    fn bind_context_thread(_binding: ContextThreadBinding) -> RuntimeStatus;
    fn destroy_context(_context: ExecutionContextHandle);
    fn destroy_address_space(_address_space: AddressSpaceHandle) -> AddressSpaceDestroyOutcome;
    fn arm_address_space_reclaim( _address_space: AddressSpaceHandle, ) -> AddressSpaceReclaimArmOutcome;
    fn address_space_membarrier_state( _address_space: AddressSpaceHandle, ) -> AddressSpaceMembarrierState;
    fn update_address_space_membarrier_state( _address_space: AddressSpaceHandle, _registration: MembarrierRegistration, _phase: MembarrierRegistrationPhase, ) -> AddressSpaceMembarrierState;
    fn synchronize_membarrier_cpu( _cpu: RuntimeCpuId, _action: RuntimeMembarrierAction, ) -> RuntimeStatus;
    [unsafe] fn switch_context(_plan: RuntimeSwitchPlan);
    fn flush_tlb_local(_start: usize, _size: usize);
    fn trace_sched_switch(_record: SchedSwitchRecord) -> Option<fn()>;
    fn emergency_console_write(_message: &str);
    fn fatal_invariant(_code: u32, _argument: usize) -> !;
}
