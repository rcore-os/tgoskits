//! A run session is exclusive across waits, while each hardware lease lasts
//! only for one pinned operation. A stopped VM can still service root changes.

use core::{
    marker::PhantomData,
    sync::atomic::{AtomicBool, Ordering},
};

use super::{Backend, Bindings, CpuSet, GuestMode, VcpuRunResult, with_bound};

/// Shared admission for all vCPUs in one VM activation.
#[derive(Default)]
pub struct Vm(AtomicBool);

impl Vm {
    /// Start closed until the owner has installed its initial root.
    pub const fn new() -> Self {
        Self(AtomicBool::new(false))
    }

    /// Publish a prepared VM after all required invalidations have finished.
    pub fn open(&self) {
        self.0.store(true, Ordering::Release);
    }

    /// Close entry before notifying vCPUs. This alone does not retire hardware.
    pub fn close(&self) {
        self.0.store(false, Ordering::Release);
    }

    /// Snapshot for wait predicates. Entry rechecks this after publishing its CPU.
    pub fn is_open(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    /// Acquire a task-local runner. Root setup is allowed before opening entry.
    pub fn begin_run<'a, C>(&'a self, vcpu: &'a Vcpu) -> Option<RunSession<'a, C>> {
        vcpu.claimed
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()?;
        if vcpu.bindings.active() {
            vcpu.claimed.store(false, Ordering::Release);
            return None;
        }
        Some(RunSession {
            vm: self,
            vcpu,
            pending: None,
            local: PhantomData,
        })
    }
}

/// Execution state retained across runner handoffs for a single vCPU.
#[derive(Default)]
pub struct Vcpu {
    claimed: AtomicBool,
    bindings: Bindings,
    mode: GuestMode,
}

impl Vcpu {
    /// Initial state with no runner, active binding or pending exit.
    pub const fn new() -> Self {
        Self {
            claimed: AtomicBool::new(false),
            bindings: Bindings::new(),
            mode: GuestMode::new(),
        }
    }

    /// Hardware ownership can outlive guest mode.
    pub fn bound(&self) -> bool {
        self.bindings.active()
    }

    /// Notification target for the current entry.
    pub fn mode(&self) -> &GuestMode {
        &self.mode
    }
}

/// The host must pin the current CPU for the entire closure, including cleanup.
/// Hardware methods and the pinned operation must not block or fault on user memory.
pub trait HostOps: Backend {
    /// Supply the actual current CPU, with migration disabled until return.
    fn with_pin<T>(&mut self, operation: impl FnOnce(&mut Self, usize) -> T) -> T;
}

/// Failure before an operation can return its owned result.
#[derive(Debug, PartialEq, Eq)]
pub enum RunError<E> {
    /// CPU is disabled, occupied, or outside this vCPU's allowed placement.
    CpuUnavailable(usize),
    /// No new hardware identity may be issued for this vCPU.
    BindingUnavailable,
    /// The backend rejected setup or isolated an unretired binding.
    Backend(E),
}

/// Non-transferable ownership of one vCPU, including any pending read effect.
#[must_use]
pub struct RunSession<'a, C> {
    vm: &'a Vm,
    vcpu: &'a Vcpu,
    pending: Option<C>,
    local: PhantomData<*mut ()>,
}

impl<C> RunSession<'_, C> {
    /// Reject an unrelated completion instead of overwriting a pending read.
    pub fn defer(&mut self, completion: C) -> Result<(), C> {
        if self.pending.is_some() {
            return Err(completion);
        }
        self.pending = Some(completion);
        Ok(())
    }

    /// Check that the host is handing this runner its own execution context.
    pub fn owns(&self, vcpu: &Vcpu) -> bool {
        core::ptr::eq(self.vcpu, vcpu)
    }

    /// Bind on a verified CPU and expose the pending effect only after load.
    /// The host can also use this scope for maintenance while entry is closed.
    pub fn run_once<H: HostOps, T>(
        &mut self,
        cpus: &CpuSet,
        exclusive_cpu: Option<usize>,
        host: &mut H,
        operation: impl FnOnce(&mut H, &mut Loaded<'_, C>) -> T,
    ) -> Result<T, RunError<H::Error>> {
        host.with_pin(|host, cpu| {
            if exclusive_cpu.is_some_and(|id| id != cpu) {
                return Err(RunError::CpuUnavailable(cpu));
            }
            let binding = self
                .vcpu
                .bindings
                .try_begin(cpu)
                .ok_or(RunError::BindingUnavailable)?;
            let _cpu = cpus
                .claim(cpu, &self.vcpu.bindings)
                .ok_or(RunError::CpuUnavailable(cpu))?;
            with_bound(binding, host, |host| {
                let mut loaded = Loaded {
                    vm: self.vm,
                    cpu,
                    vcpu: self.vcpu,
                    pending: &mut self.pending,
                    local: PhantomData,
                };
                operation(host, &mut loaded)
            })
            .map_err(RunError::Backend)
        })
    }
}

impl<C> Drop for RunSession<'_, C> {
    fn drop(&mut self) {
        self.vcpu.claimed.store(false, Ordering::Release);
    }
}

/// Valid for a single CPU pin and successful hardware load.
pub struct Loaded<'a, C> {
    vm: &'a Vm,
    cpu: usize,
    vcpu: &'a Vcpu,
    pending: &'a mut Option<C>,
    local: PhantomData<*mut ()>,
}

impl<C> Loaded<'_, C> {
    /// Consume a completed device effect once. Root maintenance leaves it alone.
    pub fn take_completion(&mut self) -> Option<C> {
        self.pending.take()
    }

    /// Enter only after publishing the bound CPU. Recheck VM admission on
    /// internal hardware reentries as well as on the initial attempt.
    pub fn enter<T, E>(
        &mut self,
        pending: impl Fn() -> bool,
        mut retry: impl FnMut() -> bool,
        operation: impl FnOnce(&mut dyn FnMut() -> bool) -> Result<T, E>,
    ) -> Result<VcpuRunResult<T>, E> {
        // A maintenance bind may leave a read pending, but guest execution cannot.
        if self.pending.is_some() {
            return Ok(VcpuRunResult::Retry);
        }
        self.vcpu
            .mode
            .enter(self.cpu, pending)
            .run(|| !self.vm.is_open() || retry(), operation)
    }
}
