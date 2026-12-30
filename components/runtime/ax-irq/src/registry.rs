//! Runtime IRQ registration, publication, and dispatch.

use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use ax_lazyinit::OnceLock;
use irq_framework::{
    CpuId, CpuMask, DeferredActivation, IrqAffinity, IrqContext, IrqError, IrqFault, IrqHandle,
    IrqId, IrqLineState, IrqOps, IrqOrigin, IrqOutcome, IrqPlacement, IrqRequest, IrqReturn,
    IrqScope, IrqStatus, Registry, ShareMode, ThreadedIrq, ThreadedRoute,
};

#[cfg(any(target_arch = "riscv64", test))]
pub mod riscv64_hv;

cfg_select! {
    all(
        target_arch = "riscv64",
        feature = "host-test",
        not(target_os = "none")
    ) => {
        pub mod host;
        use host as platform;
    }
    _ => {
        use ax_plat::irq as platform;
    }
}

/// Raw synchronous cross-CPU call used by the IRQ registry.
pub type RunOnCpuSync = unsafe fn(usize, unsafe fn(*mut ()), *mut ()) -> Result<(), IrqError>;

static RUN_ON_CPU_SYNC: OnceLock<RunOnCpuSync> = OnceLock::new();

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
        in_irq_context() || THREADED_IRQ.get().is_some_and(|hooks| (hooks.in_worker)())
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
        // Keep the target check and the synchronous call on the same CPU.
        // A remote rendezvous must still admit reciprocal IPIs.
        let _pin = ax_sync::PreemptGuard::new();
        if cpu == self.current_cpu() {
            let _irq = ax_sync::IrqSaveGuard::new();
            // SAFETY: the caller retains the argument until we return, and
            // this CPU cannot migrate or take a nested maskable interrupt.
            unsafe { f(arg) };
            return Ok(());
        }

        let run_on_cpu_sync = RUN_ON_CPU_SYNC.get().ok_or(IrqError::Unsupported)?;
        // SAFETY: the installed provider retains neither the operation nor
        // its argument, which the caller keeps live until this return.
        unsafe { run_on_cpu_sync(cpu.0, f, arg) }
    }

    #[cfg(any(
        target_arch = "x86_64",
        all(
            target_arch = "riscv64",
            feature = "host-test",
            not(target_os = "none")
        )
    ))]
    fn synchronize_entry(&self, irq: IrqId, cpu: CpuId) -> Result<(), IrqError> {
        platform::synchronize_entry(irq, cpu)
    }

    fn set_enabled(&self, irq: IrqId, _cpu: Option<CpuId>, enabled: bool) -> Result<(), IrqError> {
        platform::set_enable(irq, enabled)
    }

    fn reachable_cpus(&self, irq: IrqId) -> Result<CpuMask, IrqError> {
        platform::reachable_cpus(irq)
    }

    fn global_state(&self, irq: IrqId) -> Result<IrqLineState, IrqError> {
        platform::global_state(irq)
    }

    fn set_affinity(&self, irq: IrqId, affinity: IrqAffinity) -> Result<(), IrqError> {
        platform::set_affinity(irq, affinity)
    }

    fn is_enabled(&self, irq: IrqId, cpu: Option<CpuId>) -> Result<bool, IrqError> {
        if cpu.is_some() {
            return Err(IrqError::Unsupported);
        }
        Ok(platform::global_state(irq)?.enabled)
    }

    fn is_pending(&self, _irq: IrqId, _cpu: Option<CpuId>) -> Result<bool, IrqError> {
        Err(IrqError::Unsupported)
    }

    fn is_in_service(&self, _irq: IrqId, _cpu: Option<CpuId>) -> Result<bool, IrqError> {
        Err(IrqError::Unsupported)
    }

    fn wait_for_dispatch(&self) {
        if let Some(hooks) = THREADED_IRQ.get() {
            (hooks.wait)();
        } else {
            self.relax();
        }
    }

    fn relax(&self) {
        core::hint::spin_loop();
    }
}

struct ThreadedIrqHooks {
    wait: fn(),
    in_worker: fn() -> bool,
}

static THREADED_IRQ: OnceLock<ThreadedIrqHooks> = OnceLock::new();

/// Provides scheduler progress for waits and rejects controller changes
/// from a dispatcher which would have to wait for its own activation.
pub fn set_threaded_irq_hooks(wait: fn(), in_worker: fn() -> bool) {
    THREADED_IRQ.call_once(|| ThreadedIrqHooks { wait, in_worker });
}

/// A platform IRQ dispatch held until its hardware acknowledgement completes.
pub struct PlatformIrqDispatch {
    dispatch: ThreadedIrq<'static, PlatIrqOps>,
    immediate_cpu: Option<CpuId>,
}

impl PlatformIrqDispatch {
    /// Returns the IRQ identity associated with this dispatch.
    pub fn irq(&self) -> IrqId {
        self.dispatch.irq()
    }

    /// Dispatches on the owning CPU, then completes its activation.
    pub fn run<E>(self, complete: impl FnOnce() -> Result<(), E>) -> Result<IrqOutcome, (Self, E)> {
        let Self {
            dispatch,
            immediate_cpu,
        } = self;
        let run = || {
            dispatch.run(complete).map_err(|(dispatch, error)| {
                (
                    Self {
                        dispatch,
                        immediate_cpu,
                    },
                    error,
                )
            })
        };
        if let Some(cpu) = immediate_cpu {
            // Immediate acknowledgements bypass dispatch_irq_on but retain
            // exactly the same IRQ context and self-wait prohibition.
            with_dispatch_context(Some(cpu), || {}, |_| run())
        } else {
            run()
        }
    }
}

/// Routes a registered source to its IRQ execution context.
pub fn publish_threaded_irq(
    irq: IrqId,
    activation: DeferredActivation,
) -> Result<ThreadedRoute<PlatformIrqDispatch>, IrqError> {
    let cpu = PlatIrqOps.current_cpu();
    let route = registry().publish_threaded(irq, cpu, activation)?;
    Ok(match route {
        ThreadedRoute::Unclaimed => ThreadedRoute::Unclaimed,
        ThreadedRoute::Queued(cpu) => ThreadedRoute::Queued(cpu),
        ThreadedRoute::Immediate(dispatch) => ThreadedRoute::Immediate(PlatformIrqDispatch {
            dispatch,
            immediate_cpu: Some(cpu),
        }),
    })
}

/// Claims the current CPU's next queued callback.
pub fn take_threaded_irq() -> Option<(PlatformIrqDispatch, DeferredActivation)> {
    let (dispatch, activation) = registry().take_threaded(PlatIrqOps.current_cpu())?;
    Some((
        PlatformIrqDispatch {
            dispatch,
            immediate_cpu: None,
        },
        activation,
    ))
}

static IRQ_REGISTRY: OnceLock<Registry<PlatIrqOps>> = OnceLock::new();
const WORD_BITS: usize = usize::BITS as usize;
static ONLINE_CPUS: [AtomicUsize; CpuMask::CAPACITY / WORD_BITS] =
    [const { AtomicUsize::new(0) }; CpuMask::CAPACITY / WORD_BITS];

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
///
/// CPU-local actions require a direct local source, even when registered
/// disabled. Message sources must use [`IrqScope::Global`].
///
/// A shared request may return [`IrqError::Busy`] while messages for the
/// previous handler list are queued. No action is installed. Let the worker
/// drain, then construct a new request in task context if retry is possible.
pub fn request_irq(irq: IrqId, request: IrqRequest) -> Result<IrqHandle, IrqError> {
    if matches!(request.requested_scope(), IrqScope::PerCpu { .. }) {
        platform::validate_percpu(irq)?;
    }
    registry().request(irq, request)
}

/// Replaces a live action's placement without bypassing its shared owners.
/// Call from a task with interrupts enabled for the old CPU rendezvous.
pub fn set_affinity(handle: IrqHandle, policy: IrqPlacement) -> Result<(), IrqError> {
    if !ax_plat::arch::interrupt::irqs_enabled() {
        return Err(IrqError::InIrqContext);
    }
    registry().set_affinity(handle, policy)
}

/// Returns a controller rollback failure, including failed registrations.
pub fn irq_fault(irq: IrqId) -> Option<IrqFault> {
    registry().fault(irq)
}

/// Retries only the saved rollback of an isolated IRQ.
pub fn retry_irq_recovery(irq: IrqId) -> Result<(), IrqError> {
    registry().retry_recovery(irq)
}

/// Requests a shared IRQ action. As with [`request_irq`], a busy line
/// consumes the handler without registering it.
pub fn request_shared_irq(
    irq: IrqId,
    handler: impl FnMut(IrqContext) -> IrqReturn + Send + 'static,
) -> Result<IrqHandle, IrqError> {
    request_irq(irq, IrqRequest::new(handler).share_mode(ShareMode::Shared))
}

/// Requests a direct CPU-local action. Routed messages are rejected before
/// installation, including logical leaves with local-looking IRQ numbers.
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

/// Relinquishes a device action permanently, retaining failed releases for retry.
/// The caller must keep backing alive unless callbacks were synchronized first.
pub fn retire_irq(handle: IrqHandle) -> Result<(), IrqError> {
    registry().retire(handle)
}

/// Retries outstanding device releases before reuse or CPU removal.
/// Run in task context with reciprocal interrupts enabled.
pub fn retry_retired_irqs(irq: IrqId) -> Result<(), IrqError> {
    registry().retry_retired(irq)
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

/// Returns the actual global route, including any placement fallback.
pub fn irq_affinity(handle: IrqHandle) -> Result<IrqAffinity, IrqError> {
    registry().affinity(handle)
}

/// Publishes the CPU set that the runtime is about to start.
pub fn prepare_boot_irq_targets(cpus: CpuMask) -> Result<(), IrqError> {
    registry().prepare_boot_cpus(cpus)
}

/// Marks a CPU online for pending per-CPU IRQ enables.
pub fn cpu_online(cpu: usize) -> Result<(), IrqError> {
    let word = ONLINE_CPUS
        .get(cpu / WORD_BITS)
        .ok_or(IrqError::InvalidCpu)?;
    word.fetch_or(1usize << (cpu % WORD_BITS), Ordering::Release);
    registry().cpu_online(CpuId(cpu))
}

/// Returns whether a CPU has entered the platform IRQ runtime.
pub fn is_cpu_online(cpu: usize) -> bool {
    ONLINE_CPUS
        .get(cpu / WORD_BITS)
        .is_some_and(|word| word.load(Ordering::Acquire) & (1usize << (cpu % WORD_BITS)) != 0)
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
    with_dispatch_context(expected_cpu, acknowledge_controller, |cpu| {
        registry().dispatch(irq, cpu, origin)
    })
}

fn with_dispatch_context<T>(
    expected_cpu: Option<CpuId>,
    acknowledge_controller: impl FnOnce(),
    dispatch: impl FnOnce(CpuId) -> T,
) -> T {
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
                    dispatch(cpu)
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
            TrapVector, resolve_percpu, send_ipi,
        },
    };
    use irq_framework::AutoEnable;

    use super::*;
    use crate::test_sync::IRQS_ENABLED;

    static ENABLED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    static ENABLE_CALLS: AtomicUsize = AtomicUsize::new(0);
    static LINE_WRITES: AtomicUsize = AtomicUsize::new(0);
    static SOURCE_LOOKUPS: AtomicUsize = AtomicUsize::new(0);
    static FAIL_ENABLE: AtomicUsize = AtomicUsize::new(0);
    static FAIL_SEND_IPI: AtomicUsize = AtomicUsize::new(0);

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
            LINE_WRITES.fetch_add(1, Ordering::Relaxed);
            if enabled {
                ENABLE_CALLS.fetch_add(1, Ordering::Relaxed);
                if FAIL_ENABLE.load(Ordering::Relaxed) != 0 {
                    return Err(IrqError::Controller);
                }
            }
            ENABLED.store(enabled, Ordering::Relaxed);
            Ok(())
        }

        fn set_trigger(_irq: IrqId, _trigger: IrqTrigger) -> Result<(), IrqError> {
            Ok(())
        }

        fn reachable_cpus(_irq: IrqId) -> Result<CpuMask, IrqError> {
            Err(IrqError::Unsupported)
        }

        fn global_state(_irq: IrqId) -> Result<IrqLineState, IrqError> {
            Ok(IrqLineState {
                affinity: IrqAffinity::Any,
                enabled: ENABLED.load(Ordering::Relaxed),
            })
        }

        #[cfg(target_arch = "x86_64")]
        fn synchronize_entry(_irq: IrqId, _cpu: CpuId) -> Result<(), IrqError> {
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

        fn resolve_source(source: IrqSource) -> Result<IrqId, IrqError> {
            SOURCE_LOOKUPS.fetch_add(1, Ordering::Relaxed);
            match source {
                // Another CPU holds the physical controller while configuring an SPI.
                IrqSource::ControllerLine {
                    domain: CPU_LOCAL_IRQ_DOMAIN,
                    ..
                } => Err(IrqError::Busy),
                _ => Err(IrqError::InvalidIrq),
            }
        }

        fn resolve_percpu(hwirq: HwIrq) -> Result<IrqId, IrqError> {
            match hwirq.0 {
                // The first routed LPI has the same leaf number as SGI 0.
                8192 => Ok(IrqId::new(IrqDomainId(0xff), HwIrq(0))),
                1 => Err(IrqError::Unsupported),
                _ => Ok(IrqId::new(CPU_LOCAL_IRQ_DOMAIN, hwirq)),
            }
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
        checks_percpu_source_before_registration();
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
        let result = with_dispatch_context(Some(CpuId(0)), || {}, |_| enable_irq(handle));
        assert_eq!(result, Err(IrqError::InIrqContext));
        assert!(!irq_status(handle).unwrap().line_enabled);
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
        assert!(!ENABLED.load(Ordering::Relaxed));

        let handle = request_irq(irq, request()).unwrap();
        assert!(irq_status(handle).unwrap().action_enabled);
        assert!(irq_status(handle).unwrap().line_enabled);
        assert_eq!(ENABLE_CALLS.load(Ordering::Relaxed), 2);

        free_irq(handle).unwrap();
    }

    fn checks_percpu_source_before_registration() {
        cpu_online(0).unwrap();
        let cpus = CpuMask::from_cpu(CpuId(0));
        let local = resolve_percpu(HwIrq(0)).unwrap();
        let leaf = resolve_percpu(HwIrq(8192)).unwrap();
        assert_eq!(local.hwirq, leaf.hwirq);
        for irq in [local, resolve_percpu(HwIrq(23)).unwrap()] {
            let before = SOURCE_LOOKUPS.load(Ordering::Relaxed);
            let handle = request_percpu_irq(irq, cpus, |_| IrqReturn::Handled).unwrap();
            assert_eq!(SOURCE_LOOKUPS.load(Ordering::Relaxed), before);
            assert!(ENABLED.load(Ordering::Relaxed));
            for enabled in [false, true] {
                crate::set_local_irq_enabled(irq, enabled).unwrap();
                assert_eq!(SOURCE_LOOKUPS.load(Ordering::Relaxed), before);
                assert_eq!(ENABLED.load(Ordering::Relaxed), enabled);
            }
            assert_eq!(dispatch_irq_on(irq, CpuId(0), IrqOrigin::Kernel).called, 1);
            free_irq(handle).unwrap();
            assert!(!ENABLED.load(Ordering::Relaxed));
        }

        let writes = LINE_WRITES.load(Ordering::Relaxed);
        let reject = |irq, error| {
            let disabled = IrqRequest::new_concurrent(|_| IrqReturn::Handled)
                .scope(IrqScope::PerCpu { cpus })
                .auto_enable(AutoEnable::No);
            assert_eq!(request_irq(irq, disabled), Err(error));
            for enabled in [true, false] {
                assert_eq!(crate::set_local_irq_enabled(irq, enabled), Err(error));
            }
        };
        reject(leaf, IrqError::InvalidIrq);
        assert_eq!(
            request_percpu_irq(leaf, cpus, |_| IrqReturn::Handled),
            Err(IrqError::InvalidIrq)
        );
        #[cfg(target_arch = "aarch64")]
        {
            reject(
                IrqId::new(IrqDomainId(0xfe), HwIrq(23)),
                IrqError::InvalidIrq,
            );
            reject(resolve_percpu(HwIrq(32)).unwrap(), IrqError::InvalidIrq);
        }
        #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
        reject(IrqId::new(local.domain, HwIrq(1)), IrqError::Unsupported);
        assert_eq!(LINE_WRITES.load(Ordering::Relaxed), writes);
        assert!(!ENABLED.load(Ordering::Relaxed));
        let global = request_irq(leaf, IrqRequest::new(|_| IrqReturn::Handled)).unwrap();
        assert!(ENABLED.load(Ordering::Relaxed));
        free_irq(global).unwrap();
        assert!(!ENABLED.load(Ordering::Relaxed));
    }
}
