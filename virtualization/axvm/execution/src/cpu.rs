//! Hardware state is constructed on its home CPU. Entry and invalidation
//! share the same published CPU set, including CPUs with a retained binding.

use core::sync::atomic::{AtomicUsize, Ordering};

use axvm_types::{VmArchPerCpuOps, VmBackendError, VmBackendResult};

/// One physical CPU's backend. The host owns pinning and initialization order.
pub struct CpuState<A: VmArchPerCpuOps>(Option<(usize, A)>);

impl<A: VmArchPerCpuOps> CpuState<A> {
    /// Allocate an empty slot, including for static per-CPU storage.
    pub const fn empty() -> Self {
        Self(None)
    }

    /// Publish only a fully constructed backend. A failed attempt can be retried.
    pub fn init(&mut self, cpu: usize) -> VmBackendResult {
        if self.0.is_some() || bit(cpu).is_none() {
            return Err(VmBackendError::InvalidState);
        }
        self.0 = Some((cpu, A::new(cpu)?));
        Ok(())
    }

    /// Enable only on the CPU that initialized the state. The caller keeps
    /// it pinned until the capability snapshot has been published.
    pub fn enable(&mut self, cpu: usize) -> VmBackendResult<&A> {
        let Some((home, arch)) = &mut self.0 else {
            return Err(VmBackendError::InvalidState);
        };
        if cpu != *home {
            return Err(VmBackendError::InvalidState);
        }
        arch.hardware_enable()?;
        Ok(arch)
    }
}

impl<A: VmArchPerCpuOps> Drop for CpuState<A> {
    fn drop(&mut self) {
        if let Some((_, mut arch)) = self.0.take()
            && arch.is_enabled()
            && let Err(error) = arch.hardware_disable()
        {
            // Never free a backend that hardware may still reference.
            core::mem::forget(arch);
            panic!("cannot disable per-CPU virtualization: {error:?}");
        }
    }
}

/// One set per hardware owner, shared by all of its VMs.
#[derive(Default)]
pub struct CpuSet {
    enabled: AtomicUsize,
    occupied: AtomicUsize,
}

impl CpuSet {
    /// No CPU is usable until its host publishes a successful enable.
    pub const fn new() -> Self {
        Self {
            enabled: AtomicUsize::new(0),
            occupied: AtomicUsize::new(0),
        }
    }

    /// Called at boot before hardware initialization or vCPU creation.
    pub fn reset(&self) {
        assert_eq!(self.occupied.load(Ordering::Acquire), 0);
        self.enabled.store(0, Ordering::Release);
    }

    /// Publish local capability writes. Reject IDs outside the host mask.
    pub fn mark_enabled(&self, cpu: usize) -> bool {
        let Some(bit) = bit(cpu) else { return false };
        self.enabled.fetch_or(bit, Ordering::Release);
        true
    }

    /// CPUs whose hardware may contain translations for this owner.
    pub fn mask(&self) -> usize {
        self.enabled.load(Ordering::Acquire)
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
        let bit = bit(cpu)?;
        if self.mask() & bit == 0 || self.occupied.fetch_or(bit, Ordering::AcqRel) & bit != 0 {
            return None;
        }
        Some(CpuLease {
            set: self,
            bit,
            binding,
        })
    }
}

fn bit(cpu: usize) -> Option<usize> {
    (cpu < usize::BITS as usize).then(|| 1usize << cpu)
}

pub(super) struct CpuLease<'a> {
    set: &'a CpuSet,
    binding: &'a super::Bindings,
    bit: usize,
}

impl Drop for CpuLease<'_> {
    fn drop(&mut self) {
        // A failed retirement fences this CPU even against other vCPUs.
        if !self.binding.active() {
            self.set.occupied.fetch_and(!self.bit, Ordering::Release);
        }
    }
}
