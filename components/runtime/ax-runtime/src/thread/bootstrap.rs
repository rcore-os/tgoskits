use alloc::vec::Vec;

use super::*;

static TASK_SYSTEM: LazyInit<Pin<Box<TaskSystem>>> = LazyInit::new();

/// The already-running primary context is the unikernel's process owner.
///
/// Unlike a spawned runtime thread, it has no join record: returning from it
/// terminates the whole system. Retaining its generation-checked identity
/// keeps that role explicit instead of inferring it from a missing extension.
static PRIMARY_BOOTSTRAP_THREAD: LazyInit<PrimaryBootstrapThread> = LazyInit::new();

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PrimaryBootstrapThread(ThreadId);

#[ax_percpu::def_percpu]
static CPU_LOCAL: LazyInit<Pin<Box<CpuLocal>>> = LazyInit::new();

/// Arc-backed scheduler endpoint cached before this CPU becomes online.
///
/// The endpoint is immutable and shutdown-live. Scheduler-adjacent current-CPU
/// reads select it through the scheduler-owned current CPU-area boundary
/// instead of resolving a logical CPU through the global task-system registry.
#[ax_percpu::def_percpu]
static CPU_REMOTE_HANDLE: LazyInit<usize> = LazyInit::new();

/// Owner-capability address published once before this CPU becomes online.
///
/// The pointer originates from the unique pinned allocation, rather than a
/// shared `CpuLocal` borrow, so the scheduler may later reconstruct a mutable
/// owner borrow while no shared query is live.
#[ax_percpu::def_percpu]
static CPU_LOCAL_OWNER_HANDLE: usize = 0;

#[cfg(kernel_tls)]
#[ax_percpu::def_percpu]
static EARLY_BOOTSTRAP_TLS: usize = 0;

#[cfg(feature = "uspace")]
#[ax_percpu::def_percpu]
static OFFLINE_KERNEL_ROOT: usize = 0;

/// Runs one CPU-local operation under the caller's existing migration guard.
///
/// # Safety
///
/// The caller must prevent migration for the complete callback. Runtime callers
/// use this only during offline CPU bring-up, hard IRQ handling, or while a
/// scheduler/IRQ guard owns the current CPU.
pub(super) unsafe fn with_current_cpu_pin<R>(
    operation: impl for<'scope> FnOnce(&CpuPin<'scope>) -> R,
) -> R {
    unsafe { ax_percpu::with_cpu_pin(operation) }
        .unwrap_or_else(|error| panic!("task runtime CPU-local state is invalid: {error}"))
}

fn with_irq_cpu_pin<R>(operation: impl for<'scope> FnOnce(&CpuPin<'scope>) -> R) -> R {
    let _irq = crate::task::sync::IrqSaveGuard::new();
    // SAFETY: the local IRQ guard excludes scheduler migration for the complete callback.
    unsafe { with_current_cpu_pin(operation) }
}

/// Creates the global task system and the primary CPU-local scheduler object.
pub(crate) fn initialize_primary(cpu_id: usize) -> Result<(), TaskError> {
    let cpu_count = ax_percpu::cpu_num();
    let nohz_full = crate::build_info::NOHZ_FULL_MASK;
    let exclusive_pool = crate::build_info::EXCLUSIVE_CPU_POOL;
    #[cfg(feature = "boot-cpu-partition")]
    let exclusive_pool = {
        let args = ax_fs_ng::bootargs::tokens(ax_plat::boot::bootargs().unwrap_or_default());
        boot_exclusive_pool(
            exclusive_pool,
            args.iter().map(alloc::string::String::as_str),
        )?
    };
    let housekeeping = crate::build_info::HOUSEKEEPING_CPUS;
    configure_irq_housekeeping(cpu_id, cpu_count, exclusive_pool, housekeeping)?;
    if nohz_full != 0 {
        if cpu_count < u128::BITS as usize && nohz_full >> cpu_count != 0 {
            error!("runtime.nohz_full selects a CPU outside the boot topology of {cpu_count} CPUs");
            return Err(TaskError::InvalidConfiguration);
        }
        if cpu_count > 1 && !cfg!(any(feature = "ipi", feature = "wake-ipi")) {
            error!("runtime.nohz_full on SMP requires scheduler IPI delivery");
            return Err(TaskError::InvalidConfiguration);
        }
        if ax_time::scheduler_clock_stability() != ax_time::SchedulerClockStability::Stable {
            error!("runtime.nohz_full requires a stable scheduler clock");
            return Err(TaskError::InvalidConfiguration);
        }
        info!("Adaptive scheduler ticks enabled on logical CPU mask {nohz_full:#x}");
    }
    // Linux's periodic Fair balance is a scheduler-tick fallback. Keep the
    // runtime's diagnostic tick override as one complete latency bound instead
    // of leaving an independent hard-coded 10 ms balance deadline active.
    let config = TaskSystemConfig::new(cpu_count)
        .with_balance_interval_ns(crate::build_info::SCHEDULER_TICK_INTERVAL_NANOS)
        .with_nohz_full_mask(nohz_full)
        .with_exclusive_cpu_pool(exclusive_pool)
        .with_housekeeping_cpus(housekeeping);
    let capacities = (0..config.cpu_count())
        .map(|cpu| ax_plat::cpu::cpu_capacity(cpu).ok_or(TaskError::InvalidConfiguration))
        .collect::<Result<Vec<_>, _>>()?;
    let system = Box::pin(TaskSystem::new_with_cpu_capacities(config, &capacities)?);
    TASK_SYSTEM.init_once(system);
    let bootstrap = initialize_current_cpu(cpu_id)?;
    PRIMARY_BOOTSTRAP_THREAD.init_once(PrimaryBootstrapThread(bootstrap));
    Ok(())
}

// Boot arguments may add reservations, never remove statically isolated CPUs.
// The same topology check below guards both IRQ routing and task placement.
#[cfg(any(feature = "boot-cpu-partition", all(test, feature = "host-test")))]
fn boot_exclusive_pool<'a>(
    mut pool: u128,
    args: impl Iterator<Item = &'a str>,
) -> Result<u128, TaskError> {
    for arg in args.take_while(|arg| *arg != "--") {
        let Some(value) = arg.strip_prefix("ax.exclusive_cpu=") else {
            continue;
        };
        let Some(bit) = value.parse().ok().and_then(|cpu| 1_u128.checked_shl(cpu)) else {
            error!("invalid ax.exclusive_cpu logical CPU: {value}");
            return Err(TaskError::InvalidConfiguration);
        };
        pool |= bit;
    }
    Ok(pool)
}

fn configure_irq_housekeeping(
    cpu_id: usize,
    cpu_count: usize,
    exclusive_pool: u128,
    requested: u128,
) -> Result<(), TaskError> {
    if exclusive_pool == 0 && requested == 0 {
        return Ok(());
    }
    if !cfg!(all(target_arch = "aarch64", feature = "smp"))
        || !(1..=u128::BITS as usize).contains(&cpu_count)
    {
        error!("CPU partitioning requires AArch64 SMP host IRQ routing");
        return Err(TaskError::InvalidConfiguration);
    }
    let possible = u128::MAX >> (u128::BITS as usize - cpu_count);
    let shared = possible & !exclusive_pool;
    let housekeeping = if requested == 0 { shared } else { requested };
    let mut cpus = ax_irq::CpuMask::empty();
    for cpu in 0..cpu_count {
        if housekeeping & (1_u128 << cpu) != 0 {
            cpus.insert(ax_irq::CpuId(cpu));
        }
    }
    if exclusive_pool & !possible != 0
        || housekeeping & !shared != 0
        || !cpus.contains(ax_irq::CpuId(cpu_id))
    {
        error!(
            "CPU partitioning needs the boot CPU in housekeeping and all selected CPUs in the \
             boot topology"
        );
        return Err(TaskError::InvalidConfiguration);
    }
    ax_irq::initialize_housekeeping_irqs(cpus, ax_irq::CpuId(cpu_id)).map_err(|error| {
        error!("failed to constrain host IRQ routes to housekeeping CPUs: {error}");
        TaskError::InvalidConfiguration
    })
}

/// Installs temporary TLS before platform late-init can enter Rust code that
/// uses thread-local storage.
#[cfg(kernel_tls)]
pub(crate) fn initialize_early_bootstrap_tls() -> Result<(), TaskError> {
    // SAFETY: early runtime entry owns this offline CPU until publication.
    let existing = unsafe { with_current_cpu_pin(|pin| EARLY_BOOTSTRAP_TLS.read_current(pin)) };
    assert_eq!(existing, 0, "bootstrap TLS initialized twice on one CPU");
    let result = allocate_runtime_tls();
    if result.status != RuntimeStatus::Success {
        return Err(runtime_status_error(result.status));
    }
    if result.handle == 0 {
        return Err(TaskError::InvalidRuntimeHandle);
    }
    // SAFETY: success returned a fresh, non-zero runtime TLS allocation.
    let early_tls = unsafe { TlsHandle::from_raw(result.handle) };
    // SAFETY: this CPU remains offline, so the callback exclusively owns its
    // bootstrap slot and task TLS register.
    unsafe {
        with_current_cpu_pin(|pin| {
            // Publish the allocation owner before installing its hardware base.
            EARLY_BOOTSTRAP_TLS.write_current(pin, result.handle);
            cpu_local::install_kernel_tls(pin, runtime_tls_pointer(early_tls));
        })
    };
    Ok(())
}

/// Creates and publishes the calling secondary CPU's local scheduler object.
#[cfg(feature = "smp")]
pub(crate) fn initialize_secondary(cpu_id: usize) -> Result<(), TaskError> {
    initialize_current_cpu(cpu_id).map(|_| ())
}

/// Publishes a prepared CPU after local timer and scheduler-IPI paths are ready.
#[must_use = "local IRQs may be enabled only after consuming this publication proof"]
pub(crate) struct PublishedCpuOnline(());

/// Publishes a prepared CPU after local timer and scheduler-IPI paths are ready.
pub(crate) fn publish_current_cpu_online() -> Result<PublishedCpuOnline, TaskError> {
    let system = task_system().ok_or(TaskError::NotInitialized)?;
    with_current_cpu_local_mut_for_boot(|cpu| system.bring_cpu_online(cpu))?;
    Ok(PublishedCpuOnline(()))
}

/// Starts the single ordinary-context worker for scheduler callbacks/reaping.
pub(crate) fn start_deferred_task_work_service() -> Result<(), TaskError> {
    ax_task::runtime::service::start_deferred_task_work_service()
}

/// Creates this CPU's PREEMPT_RT-style soft-timer service before timer IRQs.
pub(crate) fn start_current_ktimer_service() -> Result<(), TaskError> {
    ax_task::runtime::service::start_current_ktimer_service()
}

/// Runs the owner CPU's scheduler/idle handshake forever.
pub(crate) fn run_idle() -> ! {
    let (current, idle) = with_irq_cpu_pin(|pin| {
        let cpu = current_cpu_remote(pin)
            .expect("idle entry requires the initialized current-CPU scheduler endpoint");
        (cpu.current_thread(), cpu.idle_thread())
    });
    let entry_action = idle_entry_action(current, idle)
        .unwrap_or_else(|error| panic!("idle loop entered without scheduler ownership: {error}"));
    if entry_action == IdleEntryAction::RetireBootstrap {
        match ax_task::thread::current::exit_current_thread() {
            Err(error) => panic!("failed to retire secondary bootstrap thread: {error}"),
            Ok(()) => panic!("retired secondary bootstrap thread unexpectedly resumed"),
        }
    }
    loop {
        ax_task::runtime::switch::schedule_current_cpu()
            .unwrap_or_else(|error| panic!("idle scheduler safe point failed: {error}"));
        #[cfg(feature = "fault-injection")]
        super::creation_probe::service_idle_cpu_round_trip();
        ax_task::runtime::cpu::idle_current_cpu_once()
            .unwrap_or_else(|error| panic!("idle wait handshake failed: {error}"));
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum IdleEntryAction {
    RetireBootstrap,
    RunIdle,
}

pub(super) fn idle_entry_action(
    current: Option<ThreadId>,
    idle: Option<ThreadId>,
) -> Result<IdleEntryAction, TaskError> {
    match (current, idle) {
        (Some(current), Some(idle)) if current == idle => Ok(IdleEntryAction::RunIdle),
        (Some(_), Some(_)) => Ok(IdleEntryAction::RetireBootstrap),
        _ => Err(TaskError::InvalidConfiguration),
    }
}

fn initialize_current_cpu(cpu_id: usize) -> Result<ThreadId, TaskError> {
    let system = task_system().ok_or(TaskError::NotInitialized)?;
    let cpu_id = u32::try_from(cpu_id).map_err(|_| TaskError::InvalidCpu(u32::MAX))?;
    let owner = CpuId::new(cpu_id);
    let remote_handle = system.runtime_cpu_remote_handle(owner).into_raw();
    if remote_handle == 0 {
        return Err(TaskError::InvalidCpu(cpu_id));
    }
    #[cfg(feature = "uspace")]
    {
        let kernel_root = ax_plat::arch::paging::user_mmu::offline_root().as_usize();
        // SAFETY: this owner CPU remains offline and has not entered a
        // scheduler-managed user address space.
        unsafe { with_current_cpu_pin(|pin| OFFLINE_KERNEL_ROOT.write_current(pin, kernel_root)) };
    }
    let mut cpu = system.create_cpu_local(owner)?;
    // Bootstrap and idle contexts use this CPU's architecture-owned boot
    // stack/context. Migrating either record would resume a CPU on another
    // CPU's boot resources and break the bring-up continuation.
    let mut owner_affinity = CpuSet::empty(ax_percpu::cpu_num());
    if !owner_affinity.insert(owner) {
        return Err(TaskError::InvalidCpu(cpu_id));
    }
    let bootstrap_resources = create_bootstrap_resources()?;
    let bootstrap_context = bootstrap_resources.context();
    #[cfg(kernel_tls)]
    let bootstrap_tls = bootstrap_resources.tls();
    let bootstrap = system.install_bootstrap_thread(cpu.as_mut(), unsafe {
        // SAFETY: bootstrap_resources is a fresh unique runtime bundle.
        ThreadSpec::new(SchedulePolicy::default())
            .with_affinity(owner_affinity.clone())
            .with_resources(bootstrap_resources)
    })?;
    let bootstrap_thread = bootstrap.id();
    drop(bootstrap);
    #[cfg(kernel_tls)]
    let bootstrap_kernel_tls = runtime_tls_pointer(bootstrap_tls);
    #[cfg(not(kernel_tls))]
    let bootstrap_kernel_tls = 0;
    // Publish the physical bootstrap resources only after their scheduler
    // record owns them. A failed installation must not leave this CPU using a
    // context or TLS allocation that no scheduler record can release.
    // SAFETY: platform entry installed the final CPU area and this CPU remains
    // offline and trap-free through bootstrap context publication.
    unsafe {
        with_current_cpu_pin(|pin| {
            bind_bootstrap_runtime_context(pin, bootstrap_context, bootstrap_kernel_tls)
        })
    }
    .unwrap_or_else(|error| panic!("failed to publish bootstrap runtime context: {error}"));
    #[cfg(kernel_tls)]
    {
        // SAFETY: bootstrap still owns this offline CPU-local slot.
        let early_tls = unsafe {
            with_current_cpu_pin(|pin| {
                let handle = EARLY_BOOTSTRAP_TLS.read_current(pin);
                EARLY_BOOTSTRAP_TLS.write_current(pin, 0);
                TlsHandle::from_raw(handle)
            })
        };
        assert!(
            !early_tls.is_none(),
            "scheduler bootstrap requires early TLS ownership"
        );
        assert_eq!(
            deallocate_runtime_tls(early_tls),
            RuntimeStatus::Success,
            "failed to release early bootstrap TLS"
        );
    }
    let idle_resources = create_idle_resources();
    system.register_idle_thread(cpu.as_mut(), unsafe {
        // SAFETY: create_idle_resources returned a fresh unique bundle.
        ThreadSpec::new(SchedulePolicy::fair(Nice::ZERO, FairMode::Idle))
            .with_affinity(owner_affinity)
            .with_resources(idle_resources)
    })?;
    // SAFETY: platform entry installed the CPU area and this owner has not yet
    // published its scheduler object online.
    let owner_handle =
        (unsafe { Pin::get_unchecked_mut(cpu.as_mut()) } as *mut CpuLocal).expose_provenance();
    // SAFETY: this CPU remains offline with IRQs disabled, so it exclusively
    // owns every mutable value in its initialized final CPU area.
    unsafe {
        with_current_cpu_pin(|pin| {
            ax_percpu::with_exclusive_cpu(pin, |exclusive| {
                CPU_REMOTE_HANDLE.with_current_mut(exclusive, |slot| {
                    slot.init_once(remote_handle);
                });
                CPU_LOCAL.with_current_mut(exclusive, |slot| {
                    slot.init_once(cpu);
                });
            });
            CPU_LOCAL_OWNER_HANDLE.write_current(pin, owner_handle);
        })
    };
    crate::guard::assert_boot_preemption_held();
    Ok(bootstrap_thread)
}

pub(super) unsafe extern "C" fn idle_context_entry() -> ! {
    finish_initial_scheduler_switch();
    run_idle()
}

pub(super) fn task_system() -> Option<&'static TaskSystem> {
    TASK_SYSTEM.get().map(|system| system.as_ref().get_ref())
}

fn with_current_cpu_local_mut_for_boot<R>(
    operation: impl for<'cpu> FnOnce(Pin<&'cpu mut CpuLocal>) -> Result<R, TaskError>,
) -> Result<R, TaskError> {
    if ax_plat::arch::interrupt::irqs_enabled() {
        return Err(TaskError::InvalidConfiguration);
    }
    // SAFETY: this CPU has installed its final area but remains offline with
    // local IRQs disabled. No scheduler entry or remote owner claim can overlap
    // the exclusive borrow used to perform the one-way online transition.
    unsafe {
        with_current_cpu_pin(|pin| {
            ax_percpu::with_exclusive_cpu(pin, |exclusive| {
                CPU_LOCAL.with_current_mut(exclusive, |slot| {
                    let cpu = slot.get_mut().ok_or(TaskError::NotInitialized)?;
                    let actual = (cpu.as_ref().get_ref() as *const CpuLocal).expose_provenance();
                    let expected = CPU_LOCAL_OWNER_HANDLE.read_current(pin);
                    if expected == 0 || actual != expected {
                        return Err(TaskError::InvalidRuntimeHandle);
                    }
                    operation(cpu.as_mut())
                })
            })
        })
    }
}

pub(crate) fn current_cpu_remote(cpu_pin: &CpuPin) -> Option<&'static CpuRemote> {
    let raw = CPU_REMOTE_HANDLE.with_current(cpu_pin, |slot| {
        slot.get()
            .map(|_| initialized_cpu_remote_handle(slot).into_raw())
    })?;
    // SAFETY: bootstrap cached the Arc-backed endpoint from TaskSystem before
    // online publication, and TaskSystem retains it until shutdown.
    let remote = unsafe { &*ptr::with_exposed_provenance::<CpuRemote>(raw) };
    remote.is_online().then_some(remote)
}

pub(super) fn cpu_remote(cpu: RuntimeCpuId) -> Option<&'static CpuRemote> {
    task_system()?.cpu_remote(CpuId::new(cpu.as_u32()))
}

pub(super) fn current_cpu_owner_handles(cpu_pin: &CpuPin) -> CurrentCpuOwnerHandles {
    let local = CPU_LOCAL_OWNER_HANDLE.read_current(cpu_pin);
    assert_ne!(local, 0, "online scheduler CPU must own a CpuLocal handle");
    let remote = current_cpu_remote_handle(cpu_pin);
    // SAFETY: initialization publishes both endpoints from one exclusive CPU
    // transaction before that CPU is admitted to scheduler traffic. The
    // containing runtime keeps both endpoint allocations live until shutdown.
    unsafe { CurrentCpuOwnerHandles::new(CurrentCpuLocalHandle::from_raw(local), remote) }
}

fn current_cpu_remote_handle(cpu_pin: &CpuPin) -> CpuRemoteHandle {
    CPU_REMOTE_HANDLE.with_current(cpu_pin, initialized_cpu_remote_handle)
}

fn initialized_cpu_remote_handle(slot: &LazyInit<usize>) -> CpuRemoteHandle {
    let raw = *slot
        .get()
        .expect("online scheduler CPU must own a CpuRemote handle");
    assert_ne!(raw, 0, "scheduler CpuRemote handle must not be null");
    assert!(
        raw.is_multiple_of(core::mem::align_of::<CpuRemote>()),
        "scheduler CpuRemote handle must be aligned"
    );
    // SAFETY: initialize_current_cpu obtains this opaque handle from the
    // TaskSystem that remains owned by TASK_SYSTEM until shutdown.
    unsafe { CpuRemoteHandle::from_raw(raw) }
}

/// Reads the current CPU's cached remote endpoint without constructing a pin.
///
/// # Safety
///
/// The caller must prevent migration, context switches, and local IRQ re-entry
/// for the complete observation.
pub(super) unsafe fn scheduler_current_cpu_remote_handle() -> CpuRemoteHandle {
    unsafe { CPU_REMOTE_HANDLE.with_current_cpu_area(initialized_cpu_remote_handle) }
        .expect("scheduler current CPU area must be installed")
}

#[cfg(all(test, feature = "host-test"))]
mod tests {
    use super::*;

    #[test]
    fn boot_reservations_preserve_static_isolation_and_stop_before_init_arguments() {
        let args = [
            "ax.exclusive_cpu=2",
            "ax.exclusive_cpu=3",
            "--",
            "ax.exclusive_cpu=0",
        ];
        assert_eq!(boot_exclusive_pool(2, args.into_iter()).unwrap(), 0b1110);
        for arg in [
            "ax.exclusive_cpu=",
            "ax.exclusive_cpu=128",
            "ax.exclusive_cpu=-1",
        ] {
            assert!(matches!(
                boot_exclusive_pool(0, core::iter::once(arg)),
                Err(TaskError::InvalidConfiguration)
            ));
        }
    }

    #[test]
    fn scheduler_remote_handle_uses_pre_pin_current_cpu_area() {
        std::thread::spawn(|| {
            let system = TaskSystem::new(TaskSystemConfig::new(1)).unwrap();
            let expected = system.runtime_cpu_remote_handle(CpuId::new(0));
            assert!(!expected.is_none());

            ax_percpu::initialize_host_test_cpu();
            // SAFETY: this fresh host thread models one offline, non-migrating
            // CPU and exclusively initializes its scheduler endpoint slot.
            unsafe {
                with_current_cpu_pin(|pin| {
                    CPU_REMOTE_HANDLE.with_current(pin, |slot| {
                        slot.call_once(|| expected.into_raw());
                    });
                })
            };

            cpu_local::host_test::reset_register_read_counts();
            // SAFETY: the modeled CPU cannot migrate, switch context, or take
            // interrupts for the complete observation.
            let handle = unsafe { scheduler_current_cpu_remote_handle() };
            assert_eq!(handle, expected);
            assert_eq!(
                cpu_local::host_test::register_read_counts(),
                cpu_local::host_test::RegisterReadCounts {
                    cpu_base: 1,
                    current_context: 0,
                    binding_observations: 0,
                    initialized_area_validations: 0,
                },
                "scheduler endpoint lookup must use the pre-pin CPU-area boundary",
            );
        })
        .join()
        .expect("modeled scheduler CPU must complete endpoint lookup");
    }
}

pub(super) fn primary_bootstrap_thread() -> Option<ThreadId> {
    PRIMARY_BOOTSTRAP_THREAD.get().map(|thread| thread.0)
}

#[cfg(feature = "uspace")]
pub(super) fn offline_kernel_root(cpu_pin: &CpuPin) -> usize {
    OFFLINE_KERNEL_ROOT.read_current(cpu_pin)
}
