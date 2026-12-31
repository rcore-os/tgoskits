//! Hardware state is constructed on its home CPU. Entry and invalidation
//! share the same published CPU set, including CPUs with a retained binding.

use core::sync::atomic::{AtomicUsize, Ordering};

use axvm_types::{VmArchPerCpuOps, VmBackendError, VmBackendResult};

/// One physical CPU's backend. The host serializes setup and shutdown.
/// Static per-CPU slots may stay live for the lifetime of the machine.
/// A shorter-lived owner must explicitly disable before dropping its slot.
pub struct CpuState<'a, A: VmArchPerCpuOps> {
    slot: Option<(usize, A)>,
    phase: Phase<'a>,
}

#[derive(Clone, Copy)]
enum Phase<'a> {
    Inactive,
    Live(&'a CpuSet),
    Fenced,
}

impl<'a, A: VmArchPerCpuOps> CpuState<'a, A> {
    /// Allocate an empty slot, including for static per-CPU storage.
    pub const fn empty() -> Self {
        Self {
            slot: None,
            phase: Phase::Inactive,
        }
    }

    /// Publish only a fully constructed backend. A failed attempt can be retried.
    pub fn init(&mut self, cpu: usize) -> VmBackendResult {
        if self.slot.is_some() || bit(cpu).is_none() {
            return Err(VmBackendError::InvalidState);
        }
        self.slot = Some((cpu, A::new(cpu)?));
        Ok(())
    }

    /// Enable on the pinned home CPU and record its capabilities before
    /// publishing it. The callback must not block or fail. If a later setup
    /// step fails, roll back via [`Self::disable`] on this CPU.
    pub fn enable(
        &mut self,
        cpu: usize,
        cpus: &'a CpuSet,
        record_capabilities: impl FnOnce(&A),
    ) -> VmBackendResult {
        let Some((home, arch)) = &mut self.slot else {
            return Err(VmBackendError::InvalidState);
        };
        if cpu != *home || !matches!(self.phase, Phase::Inactive) {
            return Err(VmBackendError::InvalidState);
        }
        let lease = cpus.reserve(cpu).ok_or(VmBackendError::ResourceBusy)?;
        // Even if a live owner is being fenced, its hardware is still enabled.
        if cpus.enabled.load(Ordering::Acquire) & lease.bit != 0 {
            return Err(VmBackendError::ResourceBusy);
        }
        if let Err(error) = arch.hardware_enable() {
            // A backend may itself fail to roll back a partial enable.
            if arch.is_enabled() {
                self.phase = Phase::Fenced;
                cpus.fence(lease.bit);
            }
            return Err(error);
        }
        self.phase = Phase::Live(cpus);
        record_capabilities(arch);
        lease.publish();
        Ok(())
    }

    /// Shut down using the actual CPU supplied by [`super::HostOps::with_pin`].
    /// First close admission, drain bindings and complete all required
    /// invalidations while this CPU is still in the owner's mask. The host
    /// serializes this transition with publication and invalidation.
    ///
    /// A busy binding leaves the CPU published. Wrong-CPU or hardware failure
    /// permanently fences the slot and retains its hardware resources.
    pub fn disable(&mut self, host: &mut impl super::HostOps) -> VmBackendResult {
        let (Some((home, arch)), Phase::Live(cpus)) = (&mut self.slot, self.phase) else {
            return Err(VmBackendError::InvalidState);
        };
        let lease = cpus.reserve(*home).ok_or(VmBackendError::ResourceBusy)?;
        cpus.enabled.fetch_and(!lease.bit, Ordering::Release);
        let result = host.with_pin(|_, cpu| {
            if cpu != *home {
                return Err(VmBackendError::InvalidState);
            }
            arch.hardware_disable()
        });
        if result.is_err() {
            self.phase = Phase::Fenced;
            cpus.fence(lease.bit);
        } else {
            self.phase = Phase::Inactive;
        }
        result
    }
}

impl<A: VmArchPerCpuOps> Drop for CpuState<'_, A> {
    fn drop(&mut self) {
        if matches!(self.phase, Phase::Inactive) {
            return;
        }
        let Some((home, arch)) = self.slot.take() else {
            return;
        };
        // Drop has no CPU pin. Even a backend query may be CPU-local.
        core::mem::forget(arch);
        if let Phase::Live(cpus) = self.phase {
            cpus.fence(bit(home).expect("validated CPU"));
            panic!("CPU {home} virtualization dropped without explicit disable");
        }
    }
}

/// One set per hardware owner, shared by all of its VMs.
#[derive(Default)]
pub struct CpuSet {
    enabled: AtomicUsize,
    occupied: AtomicUsize,
    // A normal lease release must never undo a hardware owner's failure.
    fenced: AtomicUsize,
}

impl CpuSet {
    /// No CPU is usable until its host publishes a successful enable.
    pub const fn new() -> Self {
        Self {
            enabled: AtomicUsize::new(0),
            occupied: AtomicUsize::new(0),
            fenced: AtomicUsize::new(0),
        }
    }

    /// Called at boot before hardware initialization or vCPU creation.
    /// A failed hardware owner remains fenced for this set's lifetime.
    pub fn reset(&self) {
        assert_eq!(self.occupied.load(Ordering::Acquire), 0);
        self.enabled.store(0, Ordering::Release);
    }

    /// Publish capabilities for backends managed outside [`CpuState`].
    /// Reject invalid, busy or fenced CPUs.
    pub fn mark_enabled(&self, cpu: usize) -> bool {
        let Some(lease) = self.reserve(cpu) else {
            return false;
        };
        lease.publish();
        true
    }

    /// Published invalidation targets, including unretired vCPU bindings.
    pub fn mask(&self) -> usize {
        // Ignore even a publication racing a live owner's contract violation.
        self.enabled.load(Ordering::Acquire) & !self.fenced.load(Ordering::Acquire)
    }

    /// Whether the host has completed hardware setup on this CPU.
    pub fn enabled(&self, cpu: usize) -> bool {
        bit(cpu).is_some_and(|bit| self.mask() & bit != 0)
    }

    /// Run a synchronous invalidation on each enabled CPU, stopping on error.
    /// A failure leaves retirement pending. The host serializes CPU hotplug.
    pub fn invalidate_all<E>(
        &self,
        mut visit: impl FnMut(usize) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut mask = self.mask();
        while mask != 0 {
            let cpu = mask.trailing_zeros() as usize;
            visit(cpu)?;
            mask &= mask - 1;
        }
        Ok(())
    }

    pub(super) fn claim<'a>(
        &'a self,
        cpu: usize,
        binding: &'a super::Bindings,
    ) -> Option<CpuLease<'a>> {
        // Check publication *after* reserving. A racing disable that finished
        // between a prior mask read and the reservation must block this bind.
        let mut lease = self.reserve(cpu)?;
        if self.mask() & lease.bit == 0 {
            return None;
        }
        lease.binding = Some(binding);
        Some(lease)
    }

    fn fence(&self, bit: usize) {
        self.fenced.fetch_or(bit, Ordering::Release);
    }

    fn reserve(&self, cpu: usize) -> Option<CpuLease<'_>> {
        let bit = bit(cpu)?;
        if self.occupied.fetch_or(bit, Ordering::AcqRel) & bit != 0 {
            return None;
        }
        let lease = CpuLease {
            set: self,
            bit,
            binding: None,
        };
        (self.fenced.load(Ordering::Acquire) & bit == 0).then_some(lease)
    }
}

fn bit(cpu: usize) -> Option<usize> {
    (cpu < usize::BITS as usize).then(|| 1usize << cpu)
}

pub(super) struct CpuLease<'a> {
    set: &'a CpuSet,
    binding: Option<&'a super::Bindings>,
    bit: usize,
}

impl CpuLease<'_> {
    fn publish(&self) {
        self.set.enabled.fetch_or(self.bit, Ordering::Release);
    }
}

impl Drop for CpuLease<'_> {
    fn drop(&mut self) {
        // A failed retirement fences this CPU even against other vCPUs.
        if !self.binding.is_some_and(super::Bindings::active) {
            self.set.occupied.fetch_and(!self.bit, Ordering::Release);
        }
    }
}
