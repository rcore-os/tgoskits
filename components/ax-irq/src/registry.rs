//! Runtime IRQ registration, publication, and dispatch.

use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use ax_lazyinit::OnceLock;
use ax_plat::irq::{set_affinity, set_enable};
use irq_framework::{
    AutoEnable, CpuId, CpuMask, DeferredActivation, IrqAffinity, IrqContext, IrqError, IrqHandle,
    IrqId, IrqOps, IrqOrigin, IrqOutcome, IrqRequest, IrqReturn, IrqScope, IrqStatus, Registry,
    ShareMode, ThreadedIrq, ThreadedRoute,
};

/// Raw synchronous cross-CPU call used by the IRQ registry.
pub type RunOnCpuSync = unsafe fn(usize, unsafe fn(*mut ()), *mut ()) -> Result<(), IrqError>;

static RUN_ON_CPU_SYNC: OnceLock<RunOnCpuSync> = OnceLock::new();

#[cfg(target_arch = "riscv64")]
struct HostIrqReservations {
    claim: fn(IrqId) -> Result<(), IrqError>,
    release: fn(IrqId),
}

#[cfg(target_arch = "riscv64")]
static HOST_IRQ_RESERVATIONS: OnceLock<Option<HostIrqReservations>> = OnceLock::new();

/// Installs optional controller reservations before the first host IRQ request.
/// The pair is fixed for the boot lifetime so every successful claim has the
/// same release implementation. Platforms without reservations omit this call.
/// Both callbacks must support IRQ context, and failed claims must leave the
/// original reservation state intact.
#[cfg(target_arch = "riscv64")]
pub fn init_host_irq_reservations(
    claim: fn(IrqId) -> Result<(), IrqError>,
    release: fn(IrqId),
) -> Result<(), IrqError> {
    let _irq = ax_sync::IrqSaveGuard::new();
    let mut installed = false;
    HOST_IRQ_RESERVATIONS.call_once(|| {
        installed = true;
        Some(HostIrqReservations { claim, release })
    });
    if installed {
        Ok(())
    } else {
        Err(IrqError::Busy)
    }
}

/// Installs the boot-lifetime synchronous cross-CPU call provider.
///
/// # Panics
///
/// Panics if a provider has already been installed.
///
/// # Safety
///
/// The provider must invoke the supplied thunk at most once on the specified
/// CPU, with local IRQs masked. A successful return requires its completion.
/// An error must leave no in-flight call, and the provider must retain neither
/// the thunk nor its argument after returning.
///
/// ```compile_fail
/// use ax_irq::{IrqError, set_run_on_cpu_sync};
///
/// unsafe fn unverified(_: usize, _: unsafe fn(*mut ()), _: *mut ()) -> Result<(), IrqError> {
///     Ok(())
/// }
///
/// set_run_on_cpu_sync(unverified);
/// ```
pub unsafe fn set_run_on_cpu_sync(run_on_cpu_sync: RunOnCpuSync) {
    let mut installed = false;
    RUN_ON_CPU_SYNC.call_once(|| {
        installed = true;
        run_on_cpu_sync
    });
    assert!(
        installed,
        "the IRQ cross-CPU call provider was already installed"
    );
}

/// Runs a raw thunk synchronously on the requested CPU.
///
/// This is the generic owner-CPU execution bridge used by device runtimes that
/// must keep register access on one non-reentrant CPU context.
///
/// # Safety
///
/// `arg` must stay valid until this function returns, and `f` must be safe to
/// execute in the target CPU's IRQ/IPI context.
pub unsafe fn run_on_cpu_sync(
    cpu: CpuId,
    f: unsafe fn(*mut ()),
    arg: *mut (),
) -> Result<(), IrqError> {
    PlatIrqOps.run_on_cpu_sync(cpu, f, arg)
}

/// Platform implementation of the IRQ registry capabilities.
struct PlatIrqOps;

impl IrqOps for PlatIrqOps {
    type LocalIrqState = usize;

    fn current_cpu(&self) -> CpuId {
        CpuId(ax_percpu::this_cpu_id())
    }

    fn cpu_online(&self, cpu: CpuId) -> bool {
        is_cpu_online(cpu.0)
    }

    fn in_irq_context(&self) -> bool {
        in_irq_context()
    }

    fn local_irq_save(&self) -> Self::LocalIrqState {
        ax_sync::irq_save_and_disable()
    }

    fn local_irq_restore(&self, state: Self::LocalIrqState) {
        // SAFETY: `state` was returned by the matching save on this CPU.
        unsafe { ax_sync::irq_restore(state) };
    }

    fn run_on_cpu_sync(
        &self,
        cpu: CpuId,
        f: unsafe fn(*mut ()),
        arg: *mut (),
    ) -> Result<(), IrqError> {
        {
            let _guard = ax_sync::PreemptIrqSaveGuard::new();
            if cpu == self.current_cpu() {
                // SAFETY: the caller retains the argument and the guard keeps
                // execution on the selected CPU with IRQs masked.
                unsafe { f(arg) };
                return Ok(());
            }
        }

        let run_on_cpu_sync = RUN_ON_CPU_SYNC.get().ok_or(IrqError::Unsupported)?;
        // SAFETY: the installed provider retains neither the operation nor
        // its argument, which the caller keeps live until this return.
        unsafe { run_on_cpu_sync(cpu.0, f, arg) }
    }

    fn set_enabled(&self, irq: IrqId, _cpu: Option<CpuId>, enabled: bool) -> Result<(), IrqError> {
        set_enable(irq, enabled)
    }

    fn set_affinity(&self, irq: IrqId, affinity: IrqAffinity) -> Result<(), IrqError> {
        set_affinity(irq, affinity)
    }

    #[cfg(target_arch = "riscv64")]
    fn claim_line(&self, irq: IrqId) -> Result<(), IrqError> {
        let reservations = HOST_IRQ_RESERVATIONS.get().unwrap_or_else(|| {
            let _irq = ax_sync::IrqSaveGuard::new();
            HOST_IRQ_RESERVATIONS.call_once(|| None)
        });
        match reservations {
            Some(reservations) => (reservations.claim)(irq),
            None => Ok(()),
        }
    }

    #[cfg(target_arch = "riscv64")]
    fn release_line(&self, irq: IrqId) {
        if let Some(Some(reservations)) = HOST_IRQ_RESERVATIONS.get() {
            (reservations.release)(irq);
        }
    }

    fn is_enabled(&self, _irq: IrqId, _cpu: Option<CpuId>) -> Result<bool, IrqError> {
        Err(IrqError::Unsupported)
    }

    fn is_pending(&self, _irq: IrqId, _cpu: Option<CpuId>) -> Result<bool, IrqError> {
        Err(IrqError::Unsupported)
    }

    fn is_in_service(&self, _irq: IrqId, _cpu: Option<CpuId>) -> Result<bool, IrqError> {
        Err(IrqError::Unsupported)
    }

    fn wait_for_dispatch(&self) {
        if let Some(wait) = WAIT_THREADED_IRQ.get() {
            wait();
        } else {
            self.relax();
        }
    }

    fn relax(&self) {
        core::hint::spin_loop();
    }
}

static WAIT_THREADED_IRQ: OnceLock<fn()> = OnceLock::new();

/// Enables scheduler progress during task-context IRQ synchronization.
pub fn set_threaded_irq_wait(wait: fn()) {
    WAIT_THREADED_IRQ.call_once(|| wait);
}

/// A platform IRQ dispatch held until its hardware acknowledgement completes.
pub struct PlatformIrqDispatch(ThreadedIrq<'static, PlatIrqOps>);

impl PlatformIrqDispatch {
    /// Returns the IRQ identity associated with this dispatch.
    pub fn irq(&self) -> IrqId {
        self.0.irq()
    }

    /// Dispatches on the owning CPU, then completes its activation.
    pub fn run<E>(self, complete: impl FnOnce() -> Result<(), E>) -> Result<IrqOutcome, (Self, E)> {
        self.0
            .run(complete)
            .map_err(|(dispatch, error)| (Self(dispatch), error))
    }
}

/// Routes a registered source to its IRQ execution context.
pub fn publish_threaded_irq(
    irq: IrqId,
    activation: DeferredActivation,
) -> Result<ThreadedRoute<PlatformIrqDispatch>, IrqError> {
    let route = registry().publish_threaded(irq, PlatIrqOps.current_cpu(), activation)?;
    Ok(match route {
        ThreadedRoute::Unclaimed => ThreadedRoute::Unclaimed,
        ThreadedRoute::Queued(cpu) => ThreadedRoute::Queued(cpu),
        ThreadedRoute::Immediate(dispatch) => {
            ThreadedRoute::Immediate(PlatformIrqDispatch(dispatch))
        }
    })
}

/// Claims the current CPU's next queued callback.
pub fn take_threaded_irq() -> Option<(PlatformIrqDispatch, DeferredActivation)> {
    let (dispatch, activation) = registry().take_threaded(PlatIrqOps.current_cpu())?;
    Some((PlatformIrqDispatch(dispatch), activation))
}

static IRQ_REGISTRY: OnceLock<Registry<PlatIrqOps>> = OnceLock::new();
static ONLINE_CPUS: AtomicUsize = AtomicUsize::new(0);

#[ax_percpu::def_percpu]
static IRQ_CONTEXT_DEPTH: AtomicU32 = AtomicU32::new(0);

fn registry() -> &'static Registry<PlatIrqOps> {
    IRQ_REGISTRY.call_once(|| Registry::new(PlatIrqOps))
}

/// Confines global host IRQ routes before the first registry user initializes it.
pub fn initialize_housekeeping_irqs(cpus: CpuMask, default_cpu: CpuId) -> Result<(), IrqError> {
    let mut installed = false;
    IRQ_REGISTRY.get_or_try_init(|| -> Result<_, IrqError> {
        let registry = Registry::with_housekeeping(PlatIrqOps, cpus, default_cpu)?;
        installed = true;
        Ok(registry)
    })?;
    if installed {
        Ok(())
    } else {
        Err(IrqError::Busy)
    }
}

/// Rejects CPU offline while a global IRQ route still needs the CPU.
pub fn close_global_irq_target(cpu: CpuId) -> Result<(), IrqError> {
    IRQ_REGISTRY
        .get()
        .map_or(Ok(()), |registry| registry.close_global_target(cpu))
}

/// Permits new global IRQ routes to an online CPU.
pub fn reopen_global_irq_target(cpu: CpuId) {
    if let Some(registry) = IRQ_REGISTRY.get() {
        registry.reopen_global_target(cpu);
    }
}

/// Returns whether the current CPU is dispatching an IRQ action.
pub fn in_irq_context() -> bool {
    let _irq = ax_sync::IrqSaveGuard::new();
    // SAFETY: local IRQ exclusion prevents a scheduler safe point and therefore
    // fixes the selected CPU for this single owner-local read.
    unsafe { ax_percpu::with_cpu_pin(in_irq_context_pinned) }
        .expect("the current CPU-local area must remain bound")
}

/// Tests IRQ-action context through an existing current-CPU pin.
#[doc(hidden)]
#[inline(always)]
pub fn in_irq_context_pinned(pin: &ax_percpu::CpuPin<'_>) -> bool {
    IRQ_CONTEXT_DEPTH.with_current(pin, |depth| depth.load(Ordering::Relaxed) != 0)
}

/// Requests an IRQ action through the dynamic IRQ framework.
pub fn request_irq(irq: IrqId, request: IrqRequest) -> Result<IrqHandle, IrqError> {
    let auto_enable = request.auto_enable_mode();
    let handle = registry().request(irq, request)?;
    if auto_enable == AutoEnable::Yes
        && let Err(err) = registry().enable(handle)
    {
        let _ = registry().free(handle);
        return Err(err);
    }
    Ok(handle)
}

/// Requests a shared IRQ action.
pub fn request_shared_irq(
    irq: IrqId,
    handler: impl FnMut(IrqContext) -> IrqReturn + Send + 'static,
) -> Result<IrqHandle, IrqError> {
    request_irq(irq, IrqRequest::new(handler).share_mode(ShareMode::Shared))
}

/// Requests a per-CPU IRQ action.
pub fn request_percpu_irq(
    irq: IrqId,
    cpus: CpuMask,
    handler: impl Fn(IrqContext) -> IrqReturn + Send + Sync + 'static,
) -> Result<IrqHandle, IrqError> {
    request_irq(
        irq,
        IrqRequest::new_concurrent(handler).scope(IrqScope::PerCpu { cpus }),
    )
}

/// Frees an IRQ action.
pub fn free_irq(handle: IrqHandle) -> Result<(), IrqError> {
    registry().free(handle)
}

/// Enables an IRQ action.
pub fn enable_irq(handle: IrqHandle) -> Result<(), IrqError> {
    registry().enable(handle)
}

/// Disables an IRQ action.
pub fn disable_irq(handle: IrqHandle) -> Result<(), IrqError> {
    registry().disable(handle)
}

/// Waits until no handler for this IRQ descriptor is in flight.
pub fn synchronize_irq(handle: IrqHandle) -> Result<(), IrqError> {
    registry().synchronize(handle)
}

/// Returns the status of an IRQ action.
pub fn irq_status(handle: IrqHandle) -> Result<IrqStatus, IrqError> {
    registry().status(handle)
}

/// Marks a CPU online for pending per-CPU IRQ enables.
pub fn cpu_online(cpu: usize) -> Result<(), IrqError> {
    if cpu >= usize::BITS as usize {
        return Err(IrqError::InvalidCpu);
    }
    ONLINE_CPUS.fetch_or(1usize << cpu, Ordering::AcqRel);
    registry().cpu_online(CpuId(cpu))
}

/// Returns whether a CPU has entered the platform IRQ runtime.
pub fn is_cpu_online(cpu: usize) -> bool {
    cpu < usize::BITS as usize && (ONLINE_CPUS.load(Ordering::Acquire) & (1usize << cpu)) != 0
}

/// Dispatches actions with local IRQs masked on the caller's current CPU.
///
/// # Panics
///
/// Panics if `cpu` does not identify the caller's current CPU.
pub fn dispatch_irq_on(irq: IrqId, cpu: CpuId, origin: IrqOrigin) -> IrqOutcome {
    dispatch_current(irq, Some(cpu), origin, || {})
}

fn dispatch_current(
    irq: IrqId,
    expected_cpu: Option<CpuId>,
    origin: IrqOrigin,
    acknowledge_controller: impl FnOnce(),
) -> IrqOutcome {
    struct IrqContext<'a>(&'a AtomicU32);

    impl Drop for IrqContext<'_> {
        fn drop(&mut self) {
            let previous = self.0.fetch_sub(1, Ordering::Relaxed);
            assert_ne!(previous, 0, "IRQ action exit without a matching entry");
        }
    }

    let _guard = ax_sync::PreemptIrqSaveGuard::new();
    // SAFETY: the guard excludes migration for the complete callback and
    // keeps local IRQs masked through controller acknowledgement.
    unsafe {
        ax_percpu::with_cpu_pin(|pin| {
            let cpu = CpuId(ax_percpu::current_cpu_index(pin).as_usize());
            if let Some(expected_cpu) = expected_cpu {
                assert_eq!(
                    cpu, expected_cpu,
                    "IRQ dispatch CPU must match the current CPU-local owner"
                );
            }
            dispatch_with_controller_ack(acknowledge_controller, || {
                IRQ_CONTEXT_DEPTH.with_current(pin, |depth| {
                    let previous = depth.fetch_add(1, Ordering::Relaxed);
                    assert_ne!(previous, u32::MAX, "IRQ action nesting overflow");
                    let _context = IrqContext(depth);
                    registry().dispatch(irq, cpu, origin)
                })
            })
        })
    }
    .expect("IRQ dispatch requires an installed current CPU-local area")
}

fn dispatch_with_controller_ack<T>(
    acknowledge_controller: impl FnOnce(),
    dispatch: impl FnOnce() -> T,
) -> T {
    acknowledge_controller();
    dispatch()
}

/// Acknowledges one physical IPI before dispatching its logical actions.
///
/// IPI actions may make a coalesced software delivery edge reusable. The
/// controller must therefore stop treating the previous IPI as pending or in
/// service before any action can publish a fresh physical notification.
pub fn dispatch_ipi_irq_on(
    irq: IrqId,
    cpu: CpuId,
    origin: IrqOrigin,
    acknowledge_controller: impl FnOnce(),
) -> IrqOutcome {
    dispatch_current(irq, Some(cpu), origin, acknowledge_controller)
}

/// Dispatches actions on the current CPU with local IRQs masked.
pub fn dispatch_irq(irq: IrqId, origin: IrqOrigin) -> IrqOutcome {
    dispatch_current(irq, None, origin, || {})
}

/// Tests one explicitly selected CPU's IRQ-action publication.
///
/// Callers that use this for the current CPU must retain their own migration
/// exclusion across CPU identity resolution and this atomic observation.
#[doc(hidden)]
pub fn in_irq_context_on(cpu: CpuId) -> bool {
    let Ok(cpu) = ax_percpu::CpuIndex::try_from(cpu.0) else {
        return false;
    };
    let Ok(area) = ax_percpu::area(cpu) else {
        return false;
    };
    // SAFETY: the generated symbol pointer addresses an AtomicU32 in every
    // initialized CPU area, so shared remote observation is synchronized by
    // the atomic itself and never aliases a non-atomic access.
    unsafe { IRQ_CONTEXT_DEPTH.remote_ptr(area).as_ref() }.load(Ordering::Relaxed) != 0
}

#[cfg(test)]
mod tests {
    use core::{
        cell::RefCell,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use ax_plat::{
        impl_plat_interface,
        irq::{
            CPU_LOCAL_IRQ_DOMAIN, HwIrq, IpiTarget, IrqDomainId, IrqIf, IrqSource, IrqTrigger,
            TrapVector, send_ipi,
        },
    };
    use ax_sync::interface::{CONTEXT_IRQSAVE, CONTEXT_PREEMPT_IRQSAVE, ContextState};

    use super::*;

    static ENABLE_CALLS: AtomicUsize = AtomicUsize::new(0);
    static FAIL_ENABLE: AtomicUsize = AtomicUsize::new(0);
    static FAIL_SEND_IPI: AtomicUsize = AtomicUsize::new(0);

    std::thread_local! {
        static IRQS_ENABLED: core::cell::Cell<bool> = const { core::cell::Cell::new(true) };
    }

    struct TestContextOps;

    #[ax_crate_interface::impl_interface]
    impl ax_sync::interface::ContextOps for TestContextOps {
        fn enter(context: u8) -> ContextState {
            let irqs_enabled = matches!(context, CONTEXT_IRQSAVE | CONTEXT_PREEMPT_IRQSAVE)
                && IRQS_ENABLED.replace(false);
            ContextState::new(0, usize::from(irqs_enabled))
        }

        fn exit(context: u8, state: ContextState) {
            if matches!(context, CONTEXT_IRQSAVE | CONTEXT_PREEMPT_IRQSAVE) {
                IRQS_ENABLED.set(state.irq() != 0);
            }
        }

        fn irq_return_preempt_enter() -> usize {
            0
        }

        fn irq_return_preempt_exit(_state: usize) {}

        fn hardirq_enter() {}

        fn hardirq_exit() {}
    }

    struct TestIrqIf;

    #[impl_plat_interface]
    impl IrqIf for TestIrqIf {
        fn prepare(_vector: TrapVector) {}

        fn init_boot_irqs(_cpu_id: usize) -> Result<(), IrqError> {
            Ok(())
        }

        #[cfg(feature = "smp")]
        fn init_secondary_boot_irqs(_cpu_id: usize) -> Result<(), IrqError> {
            Ok(())
        }

        fn set_enable(_irq: IrqId, enabled: bool) -> Result<(), IrqError> {
            if !enabled {
                return Ok(());
            }
            ENABLE_CALLS.fetch_add(1, Ordering::Relaxed);
            if FAIL_ENABLE.load(Ordering::Relaxed) != 0 {
                return Err(IrqError::Controller);
            }
            Ok(())
        }

        fn set_trigger(_irq: IrqId, _trigger: IrqTrigger) -> Result<(), IrqError> {
            Ok(())
        }

        fn set_affinity(_irq: IrqId, _affinity: IrqAffinity) -> Result<(), IrqError> {
            Err(IrqError::Unsupported)
        }

        fn handle(_vector: TrapVector, _origin: IrqOrigin) -> Option<IrqId> {
            None
        }

        fn send_ipi(_irq_num: IrqId, _target: IpiTarget) -> Result<(), IrqError> {
            if FAIL_SEND_IPI.load(Ordering::Relaxed) != 0 {
                return Err(IrqError::Controller);
            }
            Ok(())
        }

        fn ipi_irq() -> IrqId {
            IrqId::new(CPU_LOCAL_IRQ_DOMAIN, HwIrq(0))
        }

        fn resolve_source(_source: IrqSource) -> Result<IrqId, IrqError> {
            Err(IrqError::Unsupported)
        }

        fn resolve_percpu(_hwirq: HwIrq) -> Result<IrqId, IrqError> {
            Err(IrqError::Unsupported)
        }
    }

    #[test]
    fn send_ipi_propagates_platform_delivery_error() {
        FAIL_SEND_IPI.store(1, Ordering::Relaxed);

        assert_eq!(
            send_ipi(
                IrqId::new(CPU_LOCAL_IRQ_DOMAIN, HwIrq(0)),
                IpiTarget::Current,
            ),
            Err(IrqError::Controller),
        );

        FAIL_SEND_IPI.store(0, Ordering::Relaxed);
    }

    #[test]
    fn ipi_controller_ack_precedes_logical_dispatch() {
        let events = RefCell::new(alloc::vec::Vec::new());

        super::dispatch_with_controller_ack(
            || events.borrow_mut().push("controller-ack"),
            || events.borrow_mut().push("logical-dispatch"),
        );

        assert_eq!(*events.borrow(), ["controller-ack", "logical-dispatch"]);
    }

    #[test]
    fn irq_request_enable_and_dispatch_follow_the_action_lifecycle() {
        ax_percpu::initialize_host_test_cpu();
        checks_registration_without_enabling_the_line();
        checks_failed_activation_can_be_retried();
    }

    fn checks_registration_without_enabling_the_line() {
        let irq = IrqId::new(IrqDomainId(0xff), HwIrq(1));
        let request = IrqRequest::new(|_| {
            assert!(!IRQS_ENABLED.get());
            assert!(in_irq_context());
            IrqReturn::Handled
        })
        .auto_enable(AutoEnable::No);

        ENABLE_CALLS.store(0, Ordering::Relaxed);
        let handle = request_irq(irq, request).unwrap();

        assert_eq!(ENABLE_CALLS.load(Ordering::Relaxed), 0);
        assert!(!irq_status(handle).unwrap().action_enabled);
        assert!(!in_irq_context());
        enable_irq(handle).unwrap();
        assert!(IRQS_ENABLED.get());
        assert!(dispatch_irq_on(irq, CpuId(0), IrqOrigin::Kernel).handled);
        assert!(dispatch_irq(irq, IrqOrigin::Kernel).handled);
        assert!(IRQS_ENABLED.get());
        assert!(!in_irq_context());

        free_irq(handle).unwrap();
    }

    fn checks_failed_activation_can_be_retried() {
        let irq = IrqId::new(IrqDomainId(0xff), HwIrq(2));
        let request = || IrqRequest::new(|_| IrqReturn::Handled);

        ENABLE_CALLS.store(0, Ordering::Relaxed);
        FAIL_ENABLE.store(1, Ordering::Relaxed);
        let result = request_irq(irq, request());
        FAIL_ENABLE.store(0, Ordering::Relaxed);

        assert_eq!(result.unwrap_err(), IrqError::Controller);
        assert_eq!(ENABLE_CALLS.load(Ordering::Relaxed), 1);

        let handle = request_irq(irq, request()).unwrap();
        assert!(irq_status(handle).unwrap().action_enabled);

        free_irq(handle).unwrap();
    }
}
