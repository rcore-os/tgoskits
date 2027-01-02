use alloc::boxed::Box;
use core::{
    cell::UnsafeCell,
    fmt,
    mem::offset_of,
    ops::Range,
    pin::Pin,
    ptr::{self, NonNull},
};

use ax_percpu::{CpuPin, ExecutionContextHeader, PreparedContextSwitch, PreviousContextBinding};
use ax_plat::arch::context::{KernelTlsBase, TaskAnchor, TaskContext};
use ax_task::{
    runtime::{
        RuntimeHandleResult, RuntimeStatus,
        resource::{ExecutionContextHandle, KernelContextRequest, StackHandle, UserContextRequest},
        switch::{
            ContextThreadBinding, CurrentThreadPublication, RuntimeSwitchPlan, ThreadIdentityV1,
        },
    },
    thread::TaskError,
};

use super::{
    resources::{RuntimeStack, runtime_tls_pointer},
    runtime_status_error, with_current_cpu_pin,
};

/// Owned diagnostic for a fault in the current task's unmapped stack guard.
pub struct StackGuardPageFault {
    address: ax_memory_addr::VirtAddr,
    stack: Range<usize>,
    guard: Range<usize>,
}

impl fmt::Display for StackGuardPageFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "task stack guard page hit: fault_addr={:#x}, stack=[{:#x}..{:#x}), \
             guard=[{:#x}..{:#x})",
            self.address.as_usize(),
            self.stack.start,
            self.stack.end,
            self.guard.start,
            self.guard.end,
        )
    }
}

/// Captures a stack-guard fault without emitting a separate emergency record.
pub fn diagnose_current_stack_guard_page_fault(
    fault: ax_memory_addr::VirtAddr,
) -> Option<StackGuardPageFault> {
    #[cfg(feature = "paging")]
    {
        // The page-fault slow path may restore the faulting task's IRQ state.
        // Mask IRQs while borrowing current-context and stack ownership, then
        // restore them before the caller formats the owned diagnostic.
        let irqs_enabled = ax_plat::arch::interrupt::irqs_enabled();
        ax_plat::arch::interrupt::disable_irqs();
        // SAFETY: masked local IRQs exclude migration and context reclamation.
        // Only owned addresses escape this CPU-pinned callback.
        let diagnostic = unsafe {
            with_current_cpu_pin(|cpu_pin| {
                let context = current_runtime_context(cpu_pin).ok()?;
                let stack = context.stack.into_raw();
                if stack == 0 {
                    return None;
                }
                // SAFETY: the scheduler owns the stack until this context can
                // no longer run, and the current header keeps it on-CPU.
                let stack = &*ptr::with_exposed_provenance::<RuntimeStack>(stack);
                let super::resources::StackBacking::VirtualPages { allocation, .. } =
                    &stack.backing
                else {
                    return None;
                };
                let guard_start = allocation.reservation_range().start.as_usize();
                let guard_end = allocation.usable_range().start.as_usize();
                if !(guard_start..guard_end).contains(&fault.as_usize()) {
                    return None;
                }
                Some(StackGuardPageFault {
                    address: fault,
                    stack: guard_end..stack.usable_top,
                    guard: guard_start..guard_end,
                })
            })
        };
        if irqs_enabled {
            ax_plat::arch::interrupt::enable_irqs();
        }
        diagnostic
    }
    #[cfg(not(feature = "paging"))]
    {
        let _ = fault;
        None
    }
}

struct RuntimeSwitchTail {
    previous: NonNull<ExecutionContextHeader>,
    binding: PreviousContextBinding,
    #[cfg(feature = "qperf-metrics")]
    qperf_runtime_tail_started_ns: u64,
    #[cfg(feature = "qperf-metrics")]
    qperf_switch_started_ns: u64,
}

/// Runtime-owned architecture context and its pinned scheduler identity.
///
/// The header stays at offset zero so a current-thread publication can be
/// checked against its context handle without a second registry or per-CPU
/// pointer. `switch_tail` is written only while this context is off-CPU and is
/// consumed exactly once after it becomes current with local IRQs disabled.
#[repr(C)]
struct RuntimeContext {
    header: ExecutionContextHeader,
    publication: UnsafeCell<CurrentThreadPublication>,
    inner: UnsafeCell<TaskContext>,
    stack: StackHandle,
    switch_tail: UnsafeCell<Option<RuntimeSwitchTail>>,
}

#[derive(Clone, Copy)]
enum InitialPreemptionState {
    Enabled,
    BootstrapDisabled,
}

const _: () = assert!(offset_of!(RuntimeContext, header) == 0);

impl RuntimeContext {
    fn allocate(
        inner: TaskContext,
        stack: StackHandle,
        preemption: InitialPreemptionState,
    ) -> Result<*mut RuntimeContext, RuntimeStatus> {
        let header = match preemption {
            InitialPreemptionState::Enabled => ExecutionContextHeader::new(),
            InitialPreemptionState::BootstrapDisabled => ExecutionContextHeader::new_bootstrap(),
        };
        Ok(Box::into_raw(super::allocation::try_box(Self {
            header,
            publication: UnsafeCell::new(CurrentThreadPublication::NONE),
            inner: UnsafeCell::new(inner),
            stack,
            switch_tail: UnsafeCell::new(None),
        })?))
    }

    fn header(&self) -> Pin<&ExecutionContextHeader> {
        // SAFETY: every RuntimeContext is constructed in a Box and is never
        // moved before destruction after its header is no longer published.
        unsafe { Pin::new_unchecked(&self.header) }
    }

    fn has_switch_tail(&self) -> bool {
        // SAFETY: only the incoming scheduler continuation reads this slot;
        // the context is current and local IRQs serialize scheduler entry.
        unsafe { (*self.switch_tail.get()).is_some() }
    }

    unsafe fn stage_switch_tail(&self, tail: RuntimeSwitchTail) -> Result<(), RuntimeStatus> {
        // SAFETY: the scheduler selected this context while it is off-CPU and
        // holds the only right to prepare its next incoming continuation.
        let slot = unsafe { &mut *self.switch_tail.get() };
        if slot.is_some() {
            return Err(RuntimeStatus::Busy);
        }
        *slot = Some(tail);
        Ok(())
    }

    unsafe fn finish_switch_tail(&self) -> (u64, u64) {
        // SAFETY: the current incoming continuation owns this slot with local
        // IRQs disabled and completes the one-shot previous-binding token.
        let slot = unsafe { &mut *self.switch_tail.get() };
        let tail = slot
            .take()
            .expect("incoming runtime context is missing its switch tail");
        // SAFETY: the outgoing header stays pinned and unreclaimable through
        // the scheduler `on_cpu` handoff; this tail owns its exact epoch.
        let previous = unsafe { Pin::new_unchecked(tail.previous.as_ref()) };
        unsafe { tail.binding.finish(previous) }
            .expect("runtime switch tail did not own the exact previous CPU binding");
        #[cfg(feature = "qperf-metrics")]
        return (
            tail.qperf_runtime_tail_started_ns,
            tail.qperf_switch_started_ns,
        );
        #[cfg(not(feature = "qperf-metrics"))]
        (0, 0)
    }
}

fn runtime_context(
    handle: ExecutionContextHandle,
) -> Result<&'static RuntimeContext, RuntimeStatus> {
    if handle.is_none() {
        return Err(RuntimeStatus::InvalidHandle);
    }
    let context = ptr::with_exposed_provenance::<RuntimeContext>(handle.into_raw());
    // SAFETY: TaskRuntime receives only live handles created by this provider;
    // the scheduler retains context ownership through every runtime call.
    let context = unsafe { &*context };
    if !ptr::eq(
        ptr::addr_of!(context.header),
        context as *const RuntimeContext as *const ExecutionContextHeader,
    ) {
        return Err(RuntimeStatus::InvalidHandle);
    }
    Ok(context)
}

fn current_runtime_context(cpu_pin: &CpuPin) -> Result<&'static RuntimeContext, RuntimeStatus> {
    let current = ax_percpu::current_context(cpu_pin)
        .map_err(|_| RuntimeStatus::InvalidHandle)?
        .as_ptr()
        .expose_provenance();
    let header = ptr::with_exposed_provenance::<ExecutionContextHeader>(current);
    // SAFETY: the switch boundary validated the binding before publishing
    // this live pinned header, and the supplied CPU pin prevents migration.
    let header = unsafe { &*header };
    // RuntimeContext is `repr(C)` and the pinned header is its offset-zero
    // owner identity. The independently allocated architecture context keeps
    // ContextIdentity free of self-referential outer pointers.
    let context = unsafe { &*ptr::from_ref(header).cast::<RuntimeContext>() };
    if !ptr::eq(context.header().get_ref(), header) {
        return Err(RuntimeStatus::InvalidHandle);
    }
    Ok(context)
}

/// Immutable runtime identity captured by one safe user-execution object.
#[cfg(feature = "uspace")]
pub(super) struct RuntimeUserBinding {
    #[cfg(all(target_arch = "x86_64", feature = "fp-simd", feature = "native-uspace"))]
    context: NonNull<RuntimeContext>,
}

#[cfg(feature = "uspace")]
impl RuntimeUserBinding {
    pub(super) fn prepare_user_fp_return(&self) {
        #[cfg(all(target_arch = "x86_64", feature = "fp-simd", feature = "native-uspace"))]
        {
            // SAFETY: this binding is owned by the current task's kernel stack.
            // The final user-return boundary has local IRQs disabled, so its
            // runtime context and CPU-local FPU owner cannot change here.
            let context = unsafe { self.context.as_ref() };
            let architecture_context =
                unsafe { axplat_arch::context::native_task_context(&*context.inner.get()) };
            architecture_context.prepare_user_return_fp();
        }
    }
}

#[cfg(feature = "uspace")]
pub(super) fn bind_current_user_context(
    cpu_pin: &CpuPin<'_>,
) -> Result<RuntimeUserBinding, RuntimeStatus> {
    let context = current_runtime_context(cpu_pin)?;
    if context.has_switch_tail() {
        return Err(RuntimeStatus::UnsafeContext);
    }
    // SAFETY: the publication is immutable after context binding and the
    // current header keeps this runtime context alive.
    let publication = unsafe { *context.publication.get() };
    if !publication.identity().is_bound() || publication.owner().is_none() {
        return Err(RuntimeStatus::InvalidHandle);
    }
    Ok(RuntimeUserBinding {
        #[cfg(all(target_arch = "x86_64", feature = "fp-simd", feature = "native-uspace"))]
        context: NonNull::from(context),
    })
}

pub(super) fn bind_bootstrap_runtime_context(
    cpu_pin: &CpuPin,
    handle: ExecutionContextHandle,
    kernel_tls: usize,
) -> Result<(), TaskError> {
    let boot_context =
        ax_percpu::current_context(cpu_pin).map_err(|_| TaskError::InvalidConfiguration)?;
    if !ax_percpu::is_permanent_boot_context(boot_context)
        .map_err(|_| TaskError::InvalidConfiguration)?
    {
        return Err(TaskError::InvalidConfiguration);
    }
    let context = runtime_context(handle).map_err(runtime_status_error)?;
    // SAFETY: the CPU is still offline and trap-free, while the scheduler
    // record keeps this pinned header alive until its switch tail withdraws it.
    unsafe { ax_percpu::install_bootstrap_context(cpu_pin, context.header()) }
        .map_err(|_| TaskError::InvalidConfiguration)?;
    #[cfg(kernel_tls)]
    // SAFETY: the same offline bootstrap boundary owns the task TLS register.
    unsafe {
        cpu_local::install_kernel_tls(cpu_pin, kernel_tls);
    }
    #[cfg(not(kernel_tls))]
    assert_eq!(
        kernel_tls, 0,
        "TLS-disabled bootstrap must retain a zero TLS identity"
    );
    Ok(())
}

pub(super) fn finish_runtime_context_switch_tail() -> bool {
    #[cfg(feature = "qperf-metrics")]
    let qperf_incoming_tail_started_ns = crate::clock_event_runtime::monotonic_now().as_nanos();
    // SAFETY: TaskSystem invokes this with the scheduler baton and local IRQs
    // disabled immediately after entering the incoming context.
    let (_qperf_runtime_tail_started_ns, _qperf_switch_started_ns) = unsafe {
        with_current_cpu_pin(|cpu_pin| {
            let current = current_runtime_context(cpu_pin)
                .expect("incoming scheduler context is not runtime-owned");
            // SAFETY: the incoming context exclusively owns its staged one-shot tail.
            current.finish_switch_tail()
        })
    };
    #[cfg(feature = "qperf-metrics")]
    let qperf_incoming_tail_finished_ns = crate::clock_event_runtime::monotonic_now().as_nanos();
    #[cfg(feature = "qperf-metrics")]
    {
        ax_task::diagnostics::qperf_record_switch_scheduler_detail(
            21,
            _qperf_switch_started_ns,
            qperf_incoming_tail_started_ns,
        );
        ax_task::diagnostics::qperf_record_switch_scheduler_detail(
            22,
            qperf_incoming_tail_started_ns,
            qperf_incoming_tail_finished_ns,
        );
        ax_task::diagnostics::qperf_record_switch_phase_runtime_tail(
            _qperf_runtime_tail_started_ns,
            qperf_incoming_tail_finished_ns,
        );
    }
    super::address_space::take_context_switch_reclaim_ready()
}

pub(super) fn create_runtime_context(request: KernelContextRequest) -> RuntimeHandleResult {
    create_runtime_context_parts(request.stack, request.entry, request.tls)
}

pub(super) fn create_user_runtime_context(request: UserContextRequest) -> RuntimeHandleResult {
    #[cfg(not(feature = "uspace"))]
    {
        let _ = request;
        RuntimeHandleResult::failure(RuntimeStatus::Unsupported)
    }
    #[cfg(feature = "uspace")]
    {
        create_runtime_context_parts(request.stack, request.entry, request.tls)
    }
}

fn create_runtime_context_parts(
    stack_handle: StackHandle,
    entry: ax_task::runtime::resource::KernelEntry,
    tls_handle: ax_task::runtime::resource::TlsHandle,
) -> RuntimeHandleResult {
    #[cfg(feature = "fault-injection")]
    if super::creation_probe::record(super::creation_probe::CreationEvent::Context) {
        return RuntimeHandleResult::failure(RuntimeStatus::NoMemory);
    }
    if stack_handle.is_none() {
        return RuntimeHandleResult::failure(RuntimeStatus::InvalidHandle);
    }
    // SAFETY: the scheduler keeps the stack handle live until context destroy.
    let stack = unsafe { &*ptr::with_exposed_provenance::<RuntimeStack>(stack_handle.into_raw()) };
    let tls_pointer = runtime_tls_pointer(tls_handle);
    let mut context = match try_allocate_task_context() {
        Ok(context) => context,
        Err(status) => return RuntimeHandleResult::failure(status),
    };
    // SAFETY: the unpublished task exclusively owns this stack until context
    // teardown. Heap stacks reserve the initial frame and align both ends to
    // 16 bytes. Virtual stacks have at least one writable, page-aligned page
    // above any guard, including when reused from the cache. The runtime
    // relies on the requested stack size to cover entry and its callees.
    unsafe {
        context.init(
            entry,
            ax_memory_addr::VirtAddr::from(stack.usable_top),
            KernelTlsBase::new(tls_pointer),
        );
    }
    match RuntimeContext::allocate(context, stack_handle, InitialPreemptionState::Enabled) {
        Ok(context) => RuntimeHandleResult::success(context.expose_provenance()),
        Err(status) => RuntimeHandleResult::failure(status),
    }
}

fn try_allocate_task_context() -> Result<TaskContext, RuntimeStatus> {
    super::allocation::allocation_point()?;
    TaskContext::try_new().ok_or(RuntimeStatus::NoMemory)
}

pub(super) fn create_bootstrap_context() -> ExecutionContextHandle {
    let context = try_allocate_task_context().expect("bootstrap register state allocation failed");
    let context = RuntimeContext::allocate(
        context,
        StackHandle::NONE,
        InitialPreemptionState::BootstrapDisabled,
    )
    .expect("bootstrap context allocation failed");
    // SAFETY: Box::into_raw yields a non-null uniquely owned RuntimeContext
    // that stays live until destroy_runtime_context consumes the handle.
    unsafe { ExecutionContextHandle::from_raw(context.expose_provenance()) }
}

pub(super) fn destroy_runtime_context(handle: ExecutionContextHandle) -> RuntimeStatus {
    if handle.is_none() {
        return RuntimeStatus::InvalidHandle;
    }
    let context = ptr::with_exposed_provenance_mut::<RuntimeContext>(handle.into_raw());
    // SAFETY: the scheduler keeps the runtime handle live while asking whether
    // its physical CPU handoff has completed.
    let context_ref = unsafe { &*context };
    if context_ref.header.cpu_area().is_some() || context_ref.has_switch_tail() {
        return RuntimeStatus::Busy;
    }
    // SAFETY: the scheduler proves this context cannot run again and consumes
    // its runtime handle exactly once.
    drop(unsafe { Box::from_raw(context) });
    #[cfg(feature = "fault-injection")]
    super::creation_probe::record(super::creation_probe::CreationEvent::DropContext);
    RuntimeStatus::Success
}

pub(super) fn bind_runtime_context_thread(binding: ContextThreadBinding) -> RuntimeStatus {
    #[cfg(feature = "fault-injection")]
    if super::creation_probe::record(super::creation_probe::CreationEvent::Bind) {
        return RuntimeStatus::NoMemory;
    }
    if !binding.publication.identity().is_bound() || binding.publication.owner().is_none() {
        return RuntimeStatus::InvalidArgument;
    }
    let Ok(context) = runtime_context(binding.context) else {
        return RuntimeStatus::InvalidHandle;
    };
    // Binding is immutable and occurs exactly once before scheduler publication.
    if unsafe { *context.publication.get() } != CurrentThreadPublication::NONE {
        return RuntimeStatus::InvalidArgument;
    }
    // Context binding runs exactly once before scheduler publication, so this
    // is the sole write to the pinned current-thread publication.
    unsafe { *context.publication.get() = binding.publication };
    // Scheduler construction invokes this exactly once before the context can
    // enter a run queue. The bootstrap placeholder is likewise not consumed by
    // assembly until its first switch-out.
    unsafe { &mut *context.inner.get() }
        .set_task_anchor(TaskAnchor::new(context.header().as_non_null()));
    RuntimeStatus::Success
}

/// Reads the immutable scheduler publication owned by the current task context.
pub(super) fn scheduler_current_thread_publication() -> CurrentThreadPublication {
    // SAFETY: the architecture current source identifies this executing
    // context. Preemption may suspend and migrate it during the read, but the
    // same pinned context resumes and its publication is immutable.
    let Ok(header) = (unsafe { ax_percpu::current_context_unpinned() }) else {
        return CurrentThreadPublication::NONE;
    };
    // SAFETY: current_context_unpinned returned the live pinned header owned by
    // this executing context; its construction kind never changes.
    if unsafe { header.as_ref() }.is_permanent_boot_context() {
        return CurrentThreadPublication::NONE;
    }
    let context = header.as_ptr().cast::<RuntimeContext>();
    // SAFETY: RuntimeContext embeds the published header at offset zero and
    // remains alive while this execution context can run or resume.
    unsafe { *(*context).publication.get() }
}

/// Reads only the immutable scheduler identity owned by the current task.
pub(super) fn scheduler_current_thread_identity() -> ThreadIdentityV1 {
    scheduler_current_thread_publication().identity()
}

#[cfg(all(
    not(target_arch = "riscv64"),
    feature = "fp-simd",
    feature = "native-uspace"
))]
pub(super) fn validate_current_user_fp_clone_context() -> Result<(), TaskError> {
    if !ax_plat::arch::interrupt::irqs_enabled() || ax_irq::in_irq_context() {
        return Err(TaskError::UnsafeContext);
    }
    ax_plat::arch::interrupt::disable_irqs();
    // SAFETY: local IRQ exclusion pins the current header while validating
    // that this call originates from a runtime-owned user task context.
    let result = unsafe {
        with_current_cpu_pin(|cpu_pin| {
            current_runtime_context(cpu_pin)
                .map(|_| ())
                .map_err(runtime_status_error)
        })
    };
    ax_plat::arch::interrupt::enable_irqs();
    result
}

#[cfg(all(
    not(target_arch = "riscv64"),
    feature = "fp-simd",
    feature = "native-uspace"
))]
pub(super) fn inherit_current_user_fp_state(child_context: usize) {
    assert!(
        ax_plat::arch::interrupt::irqs_enabled() && !ax_irq::in_irq_context(),
        "FPU inheritance requires ordinary task context",
    );
    assert_ne!(child_context, 0, "FPU inheritance requires a child context");
    let child = ptr::with_exposed_provenance_mut::<RuntimeContext>(child_context);
    ax_plat::arch::interrupt::disable_irqs();
    // SAFETY: the child allocation is exclusively owned by resource creation
    // and remains unpublished. IRQ exclusion pins the current parent context
    // and its CPU-local FPU owner through the architecture FP snapshot into the child.
    unsafe {
        with_current_cpu_pin(|cpu_pin| {
            let parent = current_runtime_context(cpu_pin)
                .unwrap_or_else(|status| panic!("invalid FPU clone parent context: {status:?}"));
            assert!(!core::ptr::eq(parent, child));
            let parent_architecture_context =
                axplat_arch::context::native_task_context(&*parent.inner.get());
            let child_architecture_context =
                axplat_arch::context::native_task_context_mut(&mut *(*child).inner.get());
            parent_architecture_context.clone_user_fp_state_into(child_architecture_context);
        })
    };
    ax_plat::arch::interrupt::enable_irqs();
}

#[cfg(all(target_arch = "x86_64", feature = "fp-simd", feature = "native-uspace"))]
pub(super) fn capture_current_user_fp_state()
-> Result<axplat_arch::registers::UserXstate, TaskError> {
    if !ax_plat::arch::interrupt::irqs_enabled() || ax_irq::in_irq_context() {
        return Err(TaskError::UnsafeContext);
    }
    ax_plat::arch::interrupt::disable_irqs();
    // SAFETY: local IRQ exclusion pins the runtime context and CPU-local FPU
    // owner while the current hardware image is copied into a task-owned value.
    let result = unsafe {
        with_current_cpu_pin(|cpu_pin| {
            let context = current_runtime_context(cpu_pin).map_err(runtime_status_error)?;
            // SAFETY: this is the current architecture context and the IRQ-off
            // CPU pin excludes scheduler and remote context mutation.
            let architecture_context =
                axplat_arch::context::native_task_context(&*context.inner.get());
            Ok(architecture_context.capture_user_fp_state())
        })
    };
    ax_plat::arch::interrupt::enable_irqs();
    result
}

#[cfg(all(target_arch = "x86_64", feature = "fp-simd", feature = "native-uspace"))]
pub(super) fn replace_current_user_fp_state(
    state: axplat_arch::registers::UserXstate,
) -> Result<(), TaskError> {
    if !ax_plat::arch::interrupt::irqs_enabled() || ax_irq::in_irq_context() {
        return Err(TaskError::UnsafeContext);
    }
    ax_plat::arch::interrupt::disable_irqs();
    // SAFETY: local IRQ exclusion pins the runtime context and CPU-local FPU
    // owner through the task-memory replacement, hardware restore, and owner
    // publication transaction.
    let result = unsafe {
        with_current_cpu_pin(|cpu_pin| {
            let context = current_runtime_context(cpu_pin).map_err(runtime_status_error)?;
            // SAFETY: this is the current architecture context and IRQ
            // exclusion prevents concurrent scheduler mutation.
            let architecture_context =
                axplat_arch::context::native_task_context_mut(&mut *context.inner.get());
            architecture_context.replace_user_fp_state(state);
            Ok(())
        })
    };
    ax_plat::arch::interrupt::enable_irqs();
    result
}

#[cfg(all(
    target_arch = "aarch64",
    feature = "fp-simd",
    feature = "native-uspace"
))]
pub(super) fn capture_current_user_fp_state() -> Result<axplat_arch::registers::FpState, TaskError>
{
    if !ax_plat::arch::interrupt::irqs_enabled() || ax_irq::in_irq_context() {
        return Err(TaskError::UnsafeContext);
    }
    ax_plat::arch::interrupt::disable_irqs();
    // SAFETY: local IRQ exclusion pins the runtime context while the running
    // task's live hardware FP/SIMD image is copied into a task-owned value.
    let result = unsafe {
        with_current_cpu_pin(|cpu_pin| {
            let context = current_runtime_context(cpu_pin).map_err(runtime_status_error)?;
            // SAFETY: this is the current architecture context and the IRQ-off
            // CPU pin excludes scheduler and remote context mutation.
            let architecture_context =
                axplat_arch::context::native_task_context(&*context.inner.get());
            Ok(architecture_context.capture_user_fp_state())
        })
    };
    ax_plat::arch::interrupt::enable_irqs();
    result
}

#[cfg(all(
    target_arch = "aarch64",
    feature = "fp-simd",
    feature = "native-uspace"
))]
pub(super) fn replace_current_user_fp_state(
    state: axplat_arch::registers::FpState,
) -> Result<(), TaskError> {
    if !ax_plat::arch::interrupt::irqs_enabled() || ax_irq::in_irq_context() {
        return Err(TaskError::UnsafeContext);
    }
    ax_plat::arch::interrupt::disable_irqs();
    // SAFETY: local IRQ exclusion pins the runtime context through the
    // task-image replacement and the hardware restore, so a switch-out cannot
    // observe or save a half-installed user FP/SIMD image.
    let result = unsafe {
        with_current_cpu_pin(|cpu_pin| {
            let context = current_runtime_context(cpu_pin).map_err(runtime_status_error)?;
            // SAFETY: this is the current architecture context and IRQ
            // exclusion prevents concurrent scheduler mutation.
            let architecture_context =
                axplat_arch::context::native_task_context_mut(&mut *context.inner.get());
            architecture_context.replace_user_fp_state(state);
            Ok(())
        })
    };
    ax_plat::arch::interrupt::enable_irqs();
    result
}

pub(super) fn reset_current_user_fp_state() -> Result<(), TaskError> {
    #[cfg(all(
        any(target_arch = "x86_64", target_arch = "aarch64"),
        feature = "fp-simd",
        feature = "native-uspace"
    ))]
    {
        if !ax_plat::arch::interrupt::irqs_enabled() || ax_irq::in_irq_context() {
            return Err(TaskError::UnsafeContext);
        }
        ax_plat::arch::interrupt::disable_irqs();
        // SAFETY: local IRQ exclusion pins the current runtime context and its
        // CPU-local FPU owner through the reset and owner publication.
        let result = unsafe {
            with_current_cpu_pin(|cpu_pin| {
                let context = current_runtime_context(cpu_pin).map_err(runtime_status_error)?;
                // SAFETY: this is the currently executing architecture context;
                // IRQ exclusion prevents scheduler or interrupt re-entry.
                let architecture_context =
                    axplat_arch::context::native_task_context_mut(&mut *context.inner.get());
                architecture_context.reset_user_fp_state();
                Ok(())
            })
        };
        ax_plat::arch::interrupt::enable_irqs();
        result
    }
    #[cfg(not(all(
        any(target_arch = "x86_64", target_arch = "aarch64"),
        feature = "fp-simd",
        feature = "native-uspace"
    )))]
    {
        Ok(())
    }
}

fn prepare_runtime_thread_switch<'switch>(
    pin: &'switch CpuPin<'_>,
    previous: &'static RuntimeContext,
    next: &'static RuntimeContext,
) -> (PreparedContextSwitch<'switch>, PreviousContextBinding) {
    // `prepare_context_switch` is the single production authority for current
    // publication, previous binding and next-unbound validation. Repeating
    // those checks here would reread the architecture current-thread register
    // and split one switch transaction across two facts.
    // SAFETY: the scheduler baton pins this CPU, and both runtime contexts stay
    // live through the raw switch and incoming tail.
    unsafe { ax_percpu::prepare_context_switch(pin, previous.header(), next.header()) }
        .unwrap_or_else(|error| panic!("failed to prepare runtime context switch: {error}"))
}

#[cfg(all(
    target_arch = "riscv64",
    feature = "fp-simd",
    feature = "native-uspace"
))]
pub(super) fn install_initial_fp_state(context: usize, fp_state: axplat_arch::registers::FpState) {
    let context = ptr::with_exposed_provenance_mut::<RuntimeContext>(context);
    // SAFETY: the context allocation was just created and has not been
    // published, so this construction path exclusively owns its FP snapshot.
    unsafe {
        axplat_arch::context::native_task_context_mut(&mut *(*context).inner.get()).fp_state =
            fp_state;
    };
}

pub(super) unsafe fn switch_runtime_context(plan: RuntimeSwitchPlan) {
    let previous_address_space = plan.previous_address_space();
    let next_address_space = plan.next_address_space();
    let same_address_space = plan.same_address_space();
    let previous_raw = plan.previous_context().into_raw();
    let next_raw = plan.next_context().into_raw();
    let previous = ptr::with_exposed_provenance_mut::<RuntimeContext>(previous_raw);
    let next = ptr::with_exposed_provenance_mut::<RuntimeContext>(next_raw);
    // SAFETY: the active scheduler baton keeps local IRQs disabled for
    // preparation, publication, and the naked switch tail.
    unsafe {
        with_current_cpu_pin(|pin| {
            #[cfg(feature = "qperf-metrics")]
            let qperf_prepare_entry_finished_ns =
                crate::clock_event_runtime::monotonic_now().as_nanos();
            // SAFETY: both handles stay live and are uniquely owned by the
            // committed scheduler switch plan.
            let previous_context = &*previous;
            let next_context = &*next;
            let previous_arch_context = &mut *previous_context.inner.get();
            let next_arch_context = &*next_context.inner.get();
            debug_assert_eq!(
                previous_arch_context.task_anchor(),
                Some(TaskAnchor::new(previous_context.header().as_non_null())),
                "outgoing architecture context retained a different current header"
            );
            debug_assert_eq!(
                next_arch_context.task_anchor(),
                Some(TaskAnchor::new(next_context.header().as_non_null())),
                "incoming architecture context retained a different current header"
            );
            let prepared_address_space =
                super::address_space::prepare_runtime_address_space_switch(
                    pin,
                    previous_address_space,
                    next_address_space,
                    same_address_space,
                    super::address_space::AddressSpaceTransitionPhase::ContextSwitch,
                )
                .unwrap_or_else(|status| {
                    panic!("failed to prepare runtime address-space switch: {status:?}")
                });
            #[cfg(feature = "qperf-metrics")]
            let qperf_prepare_mm_finished_ns =
                crate::clock_event_runtime::monotonic_now().as_nanos();
            // All CPU binding, FP and active-mm validation precedes the
            // irreversible baton transfer and both commits.
            let (prepared, previous_binding) =
                prepare_runtime_thread_switch(pin, previous_context, next_context);
            #[cfg(feature = "qperf-metrics")]
            let qperf_prepare_binding_finished_ns =
                crate::clock_event_runtime::monotonic_now().as_nanos();
            assert_eq!(
                next_arch_context.task_anchor(),
                Some(TaskAnchor::new(prepared.next_header())),
                "prepared switch token must belong to the next task context",
            );
            let context_transfer = previous_arch_context.prepare_switch_to(next_arch_context);
            #[cfg(feature = "qperf-metrics")]
            let qperf_runtime_tail_started_ns =
                crate::clock_event_runtime::monotonic_now().as_nanos();
            #[cfg(feature = "qperf-metrics")]
            {
                ax_task::diagnostics::qperf_record_switch_scheduler_detail(
                    17,
                    plan.qperf_prepare_started_ns(),
                    qperf_prepare_entry_finished_ns,
                );
                ax_task::diagnostics::qperf_record_switch_scheduler_detail(
                    18,
                    qperf_prepare_entry_finished_ns,
                    qperf_prepare_mm_finished_ns,
                );
                ax_task::diagnostics::qperf_record_switch_scheduler_detail(
                    19,
                    qperf_prepare_mm_finished_ns,
                    qperf_prepare_binding_finished_ns,
                );
                ax_task::diagnostics::qperf_record_switch_scheduler_detail(
                    20,
                    qperf_prepare_binding_finished_ns,
                    qperf_runtime_tail_started_ns,
                );
                ax_task::diagnostics::qperf_record_switch_phase_prepare(
                    plan.qperf_prepare_started_ns(),
                    qperf_runtime_tail_started_ns,
                );
            }
            #[cfg(feature = "qperf-metrics")]
            let qperf_switch_started_ns = crate::clock_event_runtime::monotonic_now().as_nanos();
            let tail = RuntimeSwitchTail {
                previous: previous_context.header().as_non_null(),
                binding: previous_binding,
                #[cfg(feature = "qperf-metrics")]
                qperf_runtime_tail_started_ns,
                #[cfg(feature = "qperf-metrics")]
                qperf_switch_started_ns,
            };
            next_context
                .stage_switch_tail(tail)
                .unwrap_or_else(|status| panic!("failed to stage runtime switch tail: {status:?}"));
            // Validate the active scheduler baton once, before the first
            // irreversible switch side effect. The resulting move-only token
            // retains this exact CPU pin through the active-mm commit and is
            // then consumed by the incoming continuation handoff.
            let switch_baton = crate::guard::prepare_scheduler_switch_baton(pin);
            prepared_address_space.commit();
            switch_baton.transfer();
            // SAFETY: scheduling and IRQ exclusion remain active. Commit consumes
            // the sole publication token after the baton transfer. The next
            // operation is the prepared machine transfer; no checks, callbacks
            // or destructors run between publication and the naked switch.
            prepared.commit();
            context_transfer.switch();
        })
    };
}

#[cfg(test)]
mod tests {
    use core::mem::MaybeUninit;

    use cpu_local::{CpuAreaPrefix, CpuAreaRef, CpuIndex};

    use super::*;

    #[test]
    fn switch_tail_consumes_the_exact_previous_binding_once() {
        std::thread::spawn(|| {
            let storage = Box::leak(Box::new(MaybeUninit::<CpuAreaPrefix>::uninit()));
            let base = storage.as_mut_ptr() as usize;
            storage.write(CpuAreaPrefix::initialize(CpuIndex::try_from(0).unwrap(), base).unwrap());
            // SAFETY: the leaked prefix is initialized and remains mapped for
            // this modeled CPU's complete process lifetime.
            let area = unsafe { CpuAreaRef::from_initialized_base(base) }.unwrap();
            // SAFETY: this fresh host thread owns its CPU-local register model.
            unsafe { cpu_local::install_cpu_area(area) }.unwrap();

            let previous = RuntimeContext::allocate(
                TaskContext::try_new().expect("test register state allocation failed"),
                StackHandle::NONE,
                InitialPreemptionState::Enabled,
            )
            .unwrap();
            let next = RuntimeContext::allocate(
                TaskContext::try_new().expect("test register state allocation failed"),
                StackHandle::NONE,
                InitialPreemptionState::Enabled,
            )
            .unwrap();

            // SAFETY: both leaked runtime contexts remain pinned for the
            // modeled switch, and this host thread cannot migrate.
            unsafe {
                cpu_local::with_cpu_pin(|pin| {
                    let previous = &*previous;
                    let next = &*next;
                    cpu_local::install_bootstrap_context(pin, previous.header()).unwrap();
                    let (prepared, binding) =
                        cpu_local::prepare_context_switch(pin, previous.header(), next.header())
                            .unwrap();
                    prepared.commit();

                    next.stage_switch_tail(RuntimeSwitchTail {
                        previous: previous.header().as_non_null(),
                        binding,
                        #[cfg(feature = "qperf-metrics")]
                        qperf_runtime_tail_started_ns: 0,
                        #[cfg(feature = "qperf-metrics")]
                        qperf_switch_started_ns: 0,
                    })
                    .unwrap();
                    next.finish_switch_tail();
                    assert!(!next.has_switch_tail());
                    assert_eq!(previous.header.cpu_area(), None);
                })
            }
            .unwrap();
        })
        .join()
        .expect("modeled CPU must complete the switch tail");
    }

    #[cfg(feature = "host-test")]
    #[test]
    fn switch_prepare_reuses_current_register_and_pinned_area_identity() {
        std::thread::spawn(|| {
            let storage = Box::leak(Box::new(MaybeUninit::<CpuAreaPrefix>::uninit()));
            let base = storage.as_mut_ptr() as usize;
            storage.write(CpuAreaPrefix::initialize(CpuIndex::try_from(0).unwrap(), base).unwrap());
            // SAFETY: the leaked prefix is initialized and remains mapped for
            // this modeled CPU's complete process lifetime.
            let area = unsafe { CpuAreaRef::from_initialized_base(base) }.unwrap();
            // SAFETY: this fresh host thread owns its CPU-local register model.
            unsafe { cpu_local::install_cpu_area(area) }.unwrap();

            let previous = RuntimeContext::allocate(
                TaskContext::try_new().expect("test register state allocation failed"),
                StackHandle::NONE,
                InitialPreemptionState::Enabled,
            )
            .unwrap();
            let next = RuntimeContext::allocate(
                TaskContext::try_new().expect("test register state allocation failed"),
                StackHandle::NONE,
                InitialPreemptionState::Enabled,
            )
            .unwrap();

            // SAFETY: both leaked contexts remain pinned while the modeled CPU
            // validates and then rolls back this uncommitted switch.
            unsafe {
                cpu_local::with_cpu_pin(|pin| {
                    let previous = &*previous;
                    let next = &*next;
                    cpu_local::install_bootstrap_context(pin, previous.header()).unwrap();
                    cpu_local::host_test::reset_register_read_counts();

                    let (prepared, _binding) = prepare_runtime_thread_switch(pin, previous, next);
                    let reads = cpu_local::host_test::register_read_counts();
                    assert_eq!(
                        reads.current_context, 1,
                        "switch preparation must validate current publication exactly once"
                    );
                    assert_eq!(
                        reads.binding_observations, 1,
                        "switch preparation must observe the outgoing binding exactly once"
                    );
                    assert_eq!(
                        reads.initialized_area_validations, 0,
                        "switch preparation must reuse the area identity carried by the CPU pin"
                    );
                    drop(prepared);
                })
            }
            .unwrap();
        })
        .join()
        .expect("modeled CPU must complete switch preparation");
    }

    #[test]
    fn current_runtime_context_trusts_switch_binding_publication() {
        std::thread::spawn(|| {
            let storage = Box::leak(Box::new(MaybeUninit::<CpuAreaPrefix>::uninit()));
            let base = storage.as_mut_ptr() as usize;
            storage.write(CpuAreaPrefix::initialize(CpuIndex::try_from(0).unwrap(), base).unwrap());
            // SAFETY: the leaked prefix is initialized and remains mapped for
            // this modeled CPU's complete process lifetime.
            let area = unsafe { CpuAreaRef::from_initialized_base(base) }.unwrap();
            // SAFETY: this fresh host thread owns its CPU-local register model.
            unsafe { cpu_local::install_cpu_area(area) }.unwrap();

            let current = RuntimeContext::allocate(
                TaskContext::try_new().expect("test register state allocation failed"),
                StackHandle::NONE,
                InitialPreemptionState::Enabled,
            )
            .unwrap();

            // SAFETY: the leaked runtime context remains pinned while this
            // host thread validates the modeled current publication.
            unsafe {
                cpu_local::with_cpu_pin(|pin| {
                    let expected = &*current;
                    cpu_local::install_bootstrap_context(pin, expected.header()).unwrap();
                    cpu_local::host_test::reset_register_read_counts();

                    let observed = current_runtime_context(pin).unwrap();
                    assert!(ptr::eq(observed, expected));
                    let reads = cpu_local::host_test::register_read_counts();
                    assert_eq!(reads.current_context, 1);
                    assert_eq!(
                        reads.binding_observations, 0,
                        "the pinned current lookup must trust switch-time binding validation"
                    );
                })
            }
            .unwrap();
        })
        .join()
        .expect("modeled CPU must complete current lookup");
    }

    #[test]
    fn current_publication_queries_do_not_resample_cpu_area() {
        std::thread::spawn(|| {
            let storage = Box::leak(Box::new(MaybeUninit::<CpuAreaPrefix>::uninit()));
            let base = storage.as_mut_ptr() as usize;
            storage.write(CpuAreaPrefix::initialize(CpuIndex::try_from(0).unwrap(), base).unwrap());
            // SAFETY: the leaked prefix is initialized and remains mapped for
            // this modeled CPU's complete process lifetime.
            let area = unsafe { CpuAreaRef::from_initialized_base(base) }.unwrap();
            // SAFETY: this fresh host thread owns its CPU-local register model.
            unsafe { cpu_local::install_cpu_area(area) }.unwrap();

            let current = RuntimeContext::allocate(
                TaskContext::try_new().expect("test register state allocation failed"),
                StackHandle::NONE,
                InitialPreemptionState::Enabled,
            )
            .unwrap();

            // SAFETY: the leaked runtime context remains pinned while this
            // host thread reads its immutable scheduler publication.
            unsafe {
                cpu_local::with_cpu_pin(|pin| {
                    let current = &*current;
                    cpu_local::install_bootstrap_context(pin, current.header()).unwrap();
                    cpu_local::host_test::reset_register_read_counts();

                    assert_eq!(
                        scheduler_current_thread_publication(),
                        CurrentThreadPublication::NONE,
                    );
                    let reads = cpu_local::host_test::register_read_counts();
                    assert_eq!(reads.current_context, 1);
                    assert_eq!(
                        reads.cpu_base, 0,
                        "current publication lookup must not resample the CPU-area base",
                    );

                    cpu_local::host_test::reset_register_read_counts();
                    assert_eq!(scheduler_current_thread_identity(), ThreadIdentityV1::NONE);
                    let reads = cpu_local::host_test::register_read_counts();
                    assert_eq!(reads.current_context, 1);
                    assert_eq!(
                        reads.cpu_base, 0,
                        "current identity lookup must not resample the CPU-area base",
                    );
                })
            }
            .unwrap();
        })
        .join()
        .expect("modeled CPU must classify its current runtime context");
    }
}
