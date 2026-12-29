//! AxVM's task-independent execution boundary. The owner supplies a CPU pin,
//! hardware operations and notification transport. No scheduler or ABI is required.
#![no_std]
#![forbid(unsafe_code)]

mod cpu;
mod exit;
mod session;

use core::sync::atomic::{AtomicUsize, Ordering, fence};

pub use cpu::{CpuSet, CpuState};
pub use exit::*;
pub use session::{HostOps, Loaded, RunError, RunSession, Vcpu, Vm};

const OUTSIDE: usize = 0;
const EXITING: usize = 1;

/// Publication for a single vCPU. A pending kick is not an unload receipt.
#[derive(Default)]
pub struct GuestMode(AtomicUsize);

impl GuestMode {
    /// Starts outside guest mode, with no CPU selected.
    pub const fn new() -> Self {
        Self(AtomicUsize::new(OUTSIDE))
    }

    /// Publishes the pinned CPU before the caller's final admission check.
    /// Panics for nested entry or a CPU ID that cannot be encoded.
    pub fn enter<F: Fn() -> bool>(&self, cpu: usize, pending: F) -> GuestEntry<'_, F> {
        let running = cpu
            .checked_add(1)
            .and_then(|v| v.checked_mul(2))
            .expect("host CPU id does not fit the vCPU guest-mode publication");
        self.0
            .compare_exchange(OUTSIDE, running, Ordering::Release, Ordering::Acquire)
            .expect("nested guest entry");
        // Paired with request_exit: the entrant sees pending work or the
        // producer observes this CPU and leaves an exit request behind.
        fence(Ordering::SeqCst);
        GuestEntry {
            mode: self,
            running,
            pending,
            local: core::marker::PhantomData,
        }
    }

    /// Requests one exit after the caller has published its pending work.
    /// The first remote claimant owns notification. It must keep the returned
    /// target until transport accepts the notification or entry ends. A later
    /// `None` (including an already exiting guest) acknowledges neither delivery
    /// nor hardware unload. A failed send must not silently strand the owner.
    pub fn request_exit(&self, current_cpu: usize) -> Option<usize> {
        fence(Ordering::SeqCst);
        let old = self
            .0
            .try_update(Ordering::AcqRel, Ordering::Acquire, |word| {
                (word != OUTSIDE && word & EXITING == 0).then_some(word | EXITING)
            })
            .ok()?;
        let target = (old >> 1) - 1;
        (target != current_cpu).then_some(target)
    }

    /// Whether an exit request is currently pending on this target CPU.
    /// Only use this snapshot to retry a harmless, coalescible notification.
    /// The same CPU can be reused by a later entry. This is neither a generation
    /// check nor an acknowledgement of notification, exit, or unload.
    pub fn exit_pending_on(&self, cpu: usize) -> bool {
        let word = self.0.load(Ordering::Acquire);
        word & EXITING != 0 && (word >> 1) - 1 == cpu
    }

    /// Snapshot only. This does not prove hardware retirement or block reentry.
    pub fn outside(&self) -> bool {
        self.0.load(Ordering::Acquire) == OUTSIDE
    }
}

/// A single admission attempt. Drop only after the guest has returned or
/// entry has been canceled. The surrounding backend still needs unloading.
#[must_use]
pub struct GuestEntry<'a, F> {
    mode: &'a GuestMode,
    running: usize,
    pending: F,
    local: core::marker::PhantomData<*mut ()>,
}

/// The caller may translate an exit only after the architecture has returned.
pub enum VcpuRunResult<T> {
    /// Host policy must refresh the prepared state.
    Retry,
    /// Admission was closed or an exit was requested before entry.
    ExitRequested,
    /// The loaded architecture backend returned a guest exit.
    VmExit(T),
}

impl<F: Fn() -> bool> GuestEntry<'_, F> {
    /// Checks whether this particular entry was marked for exit.
    pub fn exit_requested(&self) -> bool {
        (self.pending)() || self.mode.0.load(Ordering::Acquire) & EXITING != 0
    }

    /// Check host work after publication. A backend that loops internally must
    /// use the supplied check before each subsequent hardware entry.
    pub fn run<T, E>(
        self,
        mut retry: impl FnMut() -> bool,
        operation: impl FnOnce(&mut dyn FnMut() -> bool) -> Result<T, E>,
    ) -> Result<VcpuRunResult<T>, E> {
        if retry() {
            return Ok(VcpuRunResult::Retry);
        }
        if self.exit_requested() {
            return Ok(VcpuRunResult::ExitRequested);
        }
        operation(&mut || !retry() && !self.exit_requested()).map(VcpuRunResult::VmExit)
    }
}

impl<F> Drop for GuestEntry<'_, F> {
    fn drop(&mut self) {
        let previous = self.mode.0.swap(OUTSIDE, Ordering::Release);
        assert_eq!(
            previous & !EXITING,
            self.running,
            "vCPU entry owner changed"
        );
    }
}

/// The failure record identifies a single attempt on the original pinned CPU.
/// The serial is local to the owning vCPU. No other instance consumes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BindingId {
    cpu: usize,
    serial: usize,
}

impl BindingId {
    /// The CPU that must complete the hardware retirement.
    pub const fn cpu(self) -> usize {
        self.cpu
    }
}

/// One execution owner per vCPU. Odd words are held, even words are free.
/// An unretired binding permanently closes admission, even if a diagnostic
/// handler in a test unwinds through its guard.
#[derive(Default)]
pub struct Bindings(AtomicUsize);

impl Bindings {
    /// An unbound vCPU with no issued identities.
    pub const fn new() -> Self {
        Self(AtomicUsize::new(0))
    }

    /// Claim ownership before loading hardware. The host must already hold
    /// the CPU pin. Never wrap or reuse a serial when the counter is exhausted.
    pub fn try_begin(&self, cpu: usize) -> Option<Binding<'_>> {
        let old = self
            .0
            .try_update(Ordering::AcqRel, Ordering::Acquire, |word| {
                if word & 1 != 0 || word.checked_add(2).is_none() {
                    return None;
                }
                Some(word + 1)
            })
            .ok()?;
        Some(Binding {
            owner: self,
            id: BindingId {
                cpu,
                serial: old / 2 + 1,
            },
            release: true,
            local: core::marker::PhantomData,
        })
    }

    /// An owner may still be unloading after guest mode has ended.
    pub fn active(&self) -> bool {
        self.0.load(Ordering::Acquire) & 1 != 0
    }
}

/// A non-transferable permit. Abandoning an unused permit is safe.
#[must_use]
pub struct Binding<'a> {
    owner: &'a Bindings,
    id: BindingId,
    release: bool,
    local: core::marker::PhantomData<*mut ()>,
}

impl Drop for Binding<'_> {
    fn drop(&mut self) {
        if self.release {
            self.owner.0.store(self.id.serial * 2, Ordering::Release);
        }
    }
}

/// Ordered teardown. Completed steps must never be replayed on a retry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetirementStep {
    /// Discard translations owned by this hardware interval.
    Invalidate,
    /// Release the stopped vCPU's control structures.
    Unbind,
    /// Restore CPU-local state owned by this interval.
    Disable,
}

/// Why a failed hardware operation did not complete on its original CPU.
#[derive(Debug, PartialEq, Eq)]
pub enum RetryFailure<E> {
    /// The backend cannot prove the failed operation is repeatable.
    NotPermitted,
    /// Migration would invalidate the CPU-local hardware ownership.
    WrongCpu(usize),
    /// The original owner retried exactly once, retaining both errors.
    Failed(E),
}

/// Kept with the hardware leases when the binding cannot be retired.
#[derive(Debug)]
pub struct RetirementFailure<E> {
    /// Pinned CPU and binding serial.
    pub binding: BindingId,
    /// All preceding steps completed. This step still owns its resources.
    pub step: RetirementStep,
    /// First error, retained even if a retry fails differently.
    pub first: E,
    /// Distinguishes disable after a failed load from disable after unbind.
    pub loaded: bool,
    /// The retry decision and, if attempted, its failure.
    pub retry: RetryFailure<E>,
}

/// An architecture backend borrowed inside the caller's non-migrating scope.
/// Implementations only undo resources that this specific binding acquired.
pub trait Backend {
    /// Preserves architecture-specific failure details.
    type Error;

    /// Acquire any per-binding CPU state. Failure leaves no such state.
    fn enable(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }

    /// Load the vCPU. Failure leaves only the preceding enable to undo.
    fn load(&mut self) -> Result<(), Self::Error>;

    /// Retire translations, including after an unsuccessful guest entry.
    fn invalidate(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }

    /// Unbind on the loading CPU. Retain hardware leases on failure.
    fn unload(&mut self) -> Result<(), Self::Error>;

    /// Undo a successful enable, including when load subsequently failed.
    fn disable(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }

    /// Report the currently pinned CPU only if the failed instruction
    /// preserved its leases and can be safely repeated. Never choose a
    /// replacement CPU. The common guard validates the original binding.
    fn retry_cpu(&self, _step: RetirementStep, _error: &Self::Error) -> Option<usize> {
        None
    }

    /// Transfer *all* hardware references and the failure to a host-owned
    /// quarantine that outlives the vCPU and its last external handle.
    ///
    /// Return the error to surface to the caller only once the host can safely
    /// release its pin (including fencing the CPU if needed). The binding stays
    /// closed permanently. The default cannot establish that guarantee.
    fn quarantine(
        &mut self,
        failure: RetirementFailure<Self::Error>,
    ) -> Result<Self::Error, RetirementFailure<Self::Error>> {
        Err(failure)
    }

    /// Stop without unwinding past a binding whose host safety is unknown.
    fn retirement_failed(&mut self, failure: RetirementFailure<Self::Error>) -> !;
}

// The caller's CPU pin encloses the whole guard. Take the cleanup obligation
// before the first undo so neither a failed step nor unwinding can replay it.
enum BindingState {
    Enabled,
    Loaded,
    Retiring,
}

struct BackendBinding<'a, 'pin, B: Backend> {
    backend: &'a mut B,
    owner: Binding<'pin>,
    state: BindingState,
}

impl<B: Backend> BackendBinding<'_, '_, B> {
    fn finish(&mut self) -> Result<(), RetirementFailure<B::Error>> {
        let loaded = match core::mem::replace(&mut self.state, BindingState::Retiring) {
            BindingState::Enabled => false,
            BindingState::Loaded => true,
            BindingState::Retiring => return Ok(()),
        };
        if loaded {
            self.retire(RetirementStep::Invalidate, B::invalidate, loaded)?;
            self.retire(RetirementStep::Unbind, B::unload, loaded)?;
        }
        self.retire(RetirementStep::Disable, B::disable, loaded)?;
        self.owner.release = true;
        Ok(())
    }

    fn retire(
        &mut self,
        step: RetirementStep,
        undo: fn(&mut B) -> Result<(), B::Error>,
        loaded: bool,
    ) -> Result<(), RetirementFailure<B::Error>> {
        let Err(first) = undo(self.backend) else {
            return Ok(());
        };
        let binding = self.owner.id;
        let retry = match self.backend.retry_cpu(step, &first) {
            None => RetryFailure::NotPermitted,
            Some(cpu) if cpu != binding.cpu => RetryFailure::WrongCpu(cpu),
            Some(_) => match undo(self.backend) {
                Ok(()) => return Ok(()),
                Err(error) => RetryFailure::Failed(error),
            },
        };
        Err(RetirementFailure {
            binding,
            step,
            first,
            loaded,
            retry,
        })
    }
}

impl<B: Backend> Drop for BackendBinding<'_, '_, B> {
    fn drop(&mut self) {
        // Only an unwind can leave cleanup pending. There is no longer a
        // caller to receive an isolation error in this case.
        if let Err(failure) = self.finish() {
            self.backend.retirement_failed(failure);
        }
    }
}

/// Run one operation inside a host CPU pin. The result stays private until
/// every acquired resource has retired on that same CPU. The caller must not
/// sleep, migrate or transfer hardware ownership from the operation.
///
/// An isolation error supersedes the operation result. In that case the
/// backend has taken custody of the hardware references and a new binding
/// cannot be issued. Failure to establish isolation stops the host.
pub fn with_bound<B: Backend, T>(
    mut owner: Binding<'_>,
    backend: &mut B,
    operation: impl FnOnce(&mut B) -> T,
) -> Result<T, B::Error> {
    backend.enable()?;
    owner.release = false;
    let mut binding = BackendBinding {
        backend,
        owner,
        state: BindingState::Enabled,
    };
    let outcome = binding.backend.load().map(|()| {
        binding.state = BindingState::Loaded;
        operation(binding.backend)
    });
    if let Err(failure) = binding.finish() {
        return Err(match binding.backend.quarantine(failure) {
            Ok(error) => error,
            Err(unsafe_host) => binding.backend.retirement_failed(unsafe_host),
        });
    }
    outcome
}

#[cfg(test)]
mod tests;
