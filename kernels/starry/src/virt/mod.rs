//! Starry host services for a single caller-driven vCPU per guest.
//! Faults and device operations belong between hardware intervals.

mod memory;
#[cfg(all(target_arch = "x86_64", feature = "kvm"))]
pub(crate) mod x86;

use alloc::sync::Arc;

pub use ax_memory_addr::{PhysAddr, VirtAddr};
pub use axaddrspace::{
    AddrSpaceError, AddrSpaceResult, MappingFlags, NestedPageTableOps, PageSize,
};
pub use axvm_execution::{
    Backend, CpuSet, RetirementFailure, RetirementStep, VcpuRunResult, VmExit,
};
use axvm_execution::{HostOps, RunError, RunSession, Vm};
pub use axvm_types::GuestPhysAddr;
pub use memory::{GuestTable, UserRegion};

use self::memory::Memory;
use crate::{
    Errno, MmPin, StarryError, StarryResult,
    mm::{SecondaryExecution, SecondaryMappings},
    sync::{Mutex, PreemptIrqSaveGuard},
};

/// A single MM registration. The MM keeps only a weak observer, so a
/// surviving VM cannot keep the process alive or be reused by another MM.
pub struct HostVm<T: GuestTable> {
    cpus: Arc<CpuSet>,
    vm: Vm,
    execution: Arc<SecondaryExecution>,
    memory: Arc<Mutex<Memory<T>>>,
    updating: Mutex<()>,
}

impl<T: GuestTable> HostVm<T> {
    /// Share one CPU set among all VMs of this hardware owner. Publish a CPU
    /// only after successful local backend setup.
    pub fn new(pin: &MmPin, cpus: Arc<CpuSet>, guest_bytes: usize) -> StarryResult<Self> {
        let memory =
            Arc::try_new(Mutex::new(Memory::new(guest_bytes)?)).map_err(|_| Errno::ENOMEM)?;
        let observer: Arc<dyn SecondaryMappings> = memory.clone();
        let execution = pin
            .lock_secondary()?
            .register_secondary(Arc::downgrade(&observer))?;
        let vm = Vm::new();
        vm.open();
        Ok(Self {
            cpus,
            vm,
            execution,
            memory,
            updating: Mutex::new(()),
        })
    }

    /// Replace the complete RAM layout. An empty slice removes all grants.
    /// May sleep while resolving faults. Concurrent edits return EBUSY.
    /// If a fault revoked the old layout and it can no longer be
    /// authorized, EAGAIN leaves entry blocked until a successful update.
    pub fn replace_memory(&self, pin: &MmPin, regions: &[UserRegion]) -> StarryResult {
        self.execution.check_mm(pin)?;
        // MM callbacks only take the memory lock, never this edit permit.
        let _edit = self.updating.try_lock().ok_or(Errno::EBUSY)?;
        memory::replace(&self.memory, pin, regions)
    }

    /// Request an exit on the CPU that actually entered the guest.
    pub fn kick(&self) {
        self.execution.kick();
    }

    /// Claim this vCPU for the calling task, including time between entries.
    pub fn begin_run<'a>(&'a self, pin: &'a MmPin) -> StarryResult<Runner<'a, T>> {
        self.execution.check_mm(pin)?;
        let session = self
            .vm
            .begin_run(self.execution.vcpu())
            .ok_or(Errno::EBUSY)?;
        Ok(Runner {
            host: self,
            pin,
            session,
        })
    }
}

/// A task-local run permit. Dropping it releases exclusive vCPU ownership.
pub struct Runner<'a, T: GuestTable> {
    host: &'a HostVm<T>,
    pin: &'a MmPin,
    session: RunSession<'a, ()>,
}

impl<T: GuestTable> Runner<'_, T> {
    /// Enter once and return an owned exit after invalidation and unload.
    /// The backend may only use the root within this binding, must not sleep
    /// or touch user memory, and must poll the predicate before internal reentry.
    pub fn run_once<B: Backend<Error = StarryError>, A>(
        &mut self,
        backend: &mut B,
        enter: impl FnOnce(&mut B, PhysAddr, &mut dyn FnMut() -> bool) -> StarryResult<VmExit<A>>,
    ) -> StarryResult<VcpuRunResult<VmExit<A>>> {
        self.run_on(&mut Pinned(backend), |cpu, root, resume| {
            enter(cpu.0, root, resume)
        })
    }

    // Hosts which do their own per-CPU capability checks still share the
    // same MM interval, published guest mode and retirement sequence.
    fn run_on<H: HostOps, A, F>(
        &mut self,
        backend: &mut H,
        enter: impl FnOnce(&mut H, PhysAddr, &mut dyn FnMut() -> bool) -> StarryResult<VmExit<A, F>>,
    ) -> StarryResult<VcpuRunResult<VmExit<A, F>>>
    where
        H::Error: Into<StarryError>,
    {
        let interval = self.pin.secondary_interval(&self.host.execution)?;
        // Neither mutex survives into the pinned section. Writers cannot
        // replace this root until the interval guard drops.
        let root = self.host.memory.lock().root()?;
        self.session
            .run_once(&self.host.cpus, None, backend, |cpu, loaded| {
                // A writer on any other CPU must be able to interrupt this
                // entry. Check the actual target while pinned, before entry.
                if ax_percpu::cpu_num() > 1
                    && !ax_runtime::irq::can_notify_cpu(ax_percpu::this_cpu_id())
                {
                    return Err(Errno::ENODEV.into());
                }
                loaded.enter(
                    || interval.interrupted(),
                    || false,
                    |resume| enter(cpu, root, resume),
                )
            })
            .map_err(|error| match error {
                RunError::CpuUnavailable(_) => StarryError::from(Errno::ENODEV),
                RunError::BindingUnavailable => Errno::EBUSY.into(),
                RunError::Backend(error) => error.into(),
            })?
    }
}

/// Keep migration and interrupts disabled from CPU selection through
/// the final disable. No binding may escape into an MM writer.
struct Pinned<'a, B>(&'a mut B);

impl<B: Backend> HostOps for Pinned<'_, B> {
    fn with_pin<R>(&mut self, operation: impl FnOnce(&mut Self, usize) -> R) -> R {
        let _guard = PreemptIrqSaveGuard::new();
        operation(self, ax_percpu::this_cpu_id())
    }
}

impl<B: Backend> Backend for Pinned<'_, B> {
    type Error = B::Error;

    fn enable(&mut self) -> Result<(), Self::Error> {
        self.0.enable()
    }

    fn load(&mut self) -> Result<(), Self::Error> {
        self.0.load()
    }

    fn invalidate(&mut self) -> Result<(), Self::Error> {
        self.0.invalidate()
    }

    fn unload(&mut self) -> Result<(), Self::Error> {
        self.0.unload()
    }

    fn disable(&mut self) -> Result<(), Self::Error> {
        self.0.disable()
    }

    fn retry_cpu(&self, step: RetirementStep, error: &Self::Error) -> Option<usize> {
        self.0.retry_cpu(step, error)
    }

    // Keep Backend's refusal to quarantine. This host has no owner that
    // could keep an unresolved hardware root alive after exit.
    fn retirement_failed(&mut self, failure: RetirementFailure<Self::Error>) -> ! {
        self.0.retirement_failed(failure)
    }
}

#[cfg(all(test, axtest))]
mod tests;
