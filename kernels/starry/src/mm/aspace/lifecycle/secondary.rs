//! MM admission and completion of secondary address-space users.
//! Each VM can enter independently. A writer closes admission before dropping
//! the MM lock to wait for the previous hardware owners.

use alloc::sync::{Arc, Weak};
use core::{
    ops::{Deref, DerefMut},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use ax_irq::IrqError;
use ax_runtime::task::sync::WaitQueue;
use axvm_execution::Vcpu;

use super::{AddrSpace, MmPin, MmState};
use crate::{
    Errno, StarryResult,
    mm::{AddressSpaceId, SecondaryMappings, SecondaryRetired},
    sync::{Mutex, MutexGuard, PreemptIrqSaveGuard},
};

/// Registered by MM, owned by one VM. A VM cannot use another MM's permit.
pub(crate) struct SecondaryExecution {
    space: AddressSpaceId,
    pub(in crate::mm) owner: Weak<dyn SecondaryMappings>,
    interval: Mutex<()>,
    interrupted: AtomicBool,
    vcpu: Vcpu,
    #[cfg(all(test, axtest))]
    notified_cpu: AtomicUsize,
    #[cfg(all(test, axtest))]
    reject_once: AtomicBool,
    #[cfg(all(test, axtest))]
    attempts: AtomicUsize,
}

impl SecondaryExecution {
    pub(in crate::mm) fn new(space: AddressSpaceId, owner: Weak<dyn SecondaryMappings>) -> Self {
        Self {
            space,
            owner,
            interval: Mutex::new(()),
            interrupted: AtomicBool::new(false),
            vcpu: Vcpu::new(),
            #[cfg(all(test, axtest))]
            notified_cpu: AtomicUsize::new(usize::MAX),
            #[cfg(all(test, axtest))]
            reject_once: AtomicBool::new(false),
            #[cfg(all(test, axtest))]
            attempts: AtomicUsize::new(0),
        }
    }

    pub(crate) fn check_mm(&self, pin: &MmPin) -> StarryResult {
        if pin.id() != self.space || self.owner.strong_count() == 0 {
            return Err(Errno::EIO.into());
        }
        if pin.state() != MmState::Live {
            return Err(Errno::EAGAIN.into());
        }
        Ok(())
    }

    pub(crate) fn vcpu(&self) -> &Vcpu {
        &self.vcpu
    }

    /// Publish host work before looking up the CPU in the execution layer.
    pub(crate) fn kick(&self) {
        self.interrupted.store(true, Ordering::Release);
        self.notify();
    }

    // Neither IRQ callers nor MM writers may sleep to retry delivery. Only
    // the writer waits for unload, outside this pinned section and all MM locks.
    fn notify(&self) {
        let _guard = PreemptIrqSaveGuard::new();
        if let Err((cpu, error)) = self.request_notification(|cpu| self.send_ipi(cpu)) {
            // There is no safe MappingGuard or unpin path for an unreachable
            // live guest. Fail closed with the interval and grants still held.
            panic!("cannot interrupt live secondary MM user on CPU {cpu}: {error:?}");
        }
    }

    /// The first remote claimant owns delivery. A racing kick gets no target,
    /// even while this one is retrying. Never clear EXITING or publish an
    /// acknowledgement: a late IPI is harmless even across CPU reuse.
    fn request_notification(
        &self,
        mut send: impl FnMut(usize) -> Result<(), IrqError>,
    ) -> Result<(), (usize, IrqError)> {
        let mode = self.vcpu.mode();
        let Some(cpu) = mode.request_exit(ax_percpu::this_cpu_id()) else {
            return Ok(());
        };
        let mut retries = 2;
        loop {
            let Err(error) = send(cpu) else {
                return Ok(());
            };
            if !mode.exit_pending_on(cpu) {
                return Ok(());
            }
            let transient = matches!(
                error,
                IrqError::Busy | IrqError::Controller | IrqError::Timeout | IrqError::NoMemory
            );
            if !transient || retries == 0 {
                return Err((cpu, error));
            }
            retries -= 1;
        }
    }

    fn send_ipi(&self, cpu: usize) -> Result<(), IrqError> {
        #[cfg(all(test, axtest))]
        {
            self.attempts.fetch_add(1, Ordering::Relaxed);
            if self.reject_once.swap(false, Ordering::AcqRel) {
                return Err(IrqError::Busy);
            }
        }
        // An unrelated sender may still fail after an in-flight coalescence.
        ax_runtime::irq::notify_cpu_armed(cpu)?;
        // Only record delivery accepted by the real IPI provider.
        #[cfg(all(test, axtest))]
        self.notified_cpu.store(cpu, Ordering::Release);
        Ok(())
    }

    #[cfg(all(test, axtest))]
    pub(crate) fn probe_notification(
        &self,
        send: impl FnMut(usize) -> Result<(), IrqError>,
    ) -> Result<(), (usize, IrqError)> {
        self.request_notification(send)
    }

    #[cfg(all(test, axtest))]
    pub(crate) fn attempts(&self) -> usize {
        self.attempts.load(Ordering::Relaxed)
    }

    #[cfg(all(test, axtest))]
    pub(crate) fn reject_next_ipi(&self) {
        self.reject_once.store(true, Ordering::Release);
    }

    #[cfg(all(test, axtest))]
    pub(crate) fn notified_cpu(&self) -> Option<usize> {
        let cpu = self.notified_cpu.load(Ordering::Acquire);
        (cpu != usize::MAX).then_some(cpu)
    }
}

impl AddrSpace {
    fn active_secondary(&self) -> Option<Arc<SecondaryExecution>> {
        // New intervals require this MM lock. A successful try_lock also
        // acquires the prior owner's release after hardware retirement.
        self.secondary
            .iter()
            .filter_map(Weak::upgrade)
            .find(|runner| runner.interval.try_lock().is_none())
    }

    pub(crate) fn secondary_ready(&self) -> bool {
        !self.mutation_gate.needs_repair() && self.pending_tlb_obligations() == 0
    }
}

/// The MM mutex serializes admission with mutation. A nonzero count spans
/// the lock-free wait for outstanding vCPUs and prevents new hardware entries.
pub struct MappingAccess {
    mappings: Arc<Mutex<AddrSpace>>,
    draining: AtomicUsize,
    ready: WaitQueue,
}

impl MappingAccess {
    pub(super) fn new(mappings: Arc<Mutex<AddrSpace>>) -> Self {
        Self {
            mappings,
            draining: AtomicUsize::new(0),
            ready: WaitQueue::new(),
        }
    }

    pub(crate) fn is_owned_by_current(&self) -> bool {
        self.mappings.is_owned_by_current()
    }

    /// The entrant releases its interval without ever reacquiring MM. No MM,
    /// page-table or secondary lock is held while sending an IPI or awaiting unload.
    pub fn lock(&self) -> MappingGuard<'_> {
        let mut mappings = self.mappings.lock();
        let mut drain = None;
        while let Some(runner) = mappings.active_secondary() {
            if drain.is_none() {
                // At most one registration per blocking caller.
                self.draining.fetch_add(1, Ordering::AcqRel);
                drain = Some(Drain(self));
            }
            drop(mappings);
            // The draining count is the pending predicate. Do not leave an
            // unrelated kick on a runner that has already returned.
            runner.notify();
            drop(runner.interval.lock());
            mappings = self.mappings.lock();
        }
        MappingGuard::new(mappings, drain)
    }

    /// Reclaim must never wait on an entry or its fault path.
    pub fn try_lock(&self) -> Option<MappingGuard<'_>> {
        let mappings = self.mappings.try_lock()?;
        if mappings.active_secondary().is_some() {
            return None;
        }
        Some(MappingGuard::new(mappings, None))
    }
}

struct Drain<'a>(&'a MappingAccess);

impl Drop for Drain<'_> {
    fn drop(&mut self) {
        if self.0.draining.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.ready.notify_all();
        }
    }
}

/// Field order matters. Unlock before dropping leases or waking entrants.
pub struct MappingGuard<'a> {
    mappings: MutexGuard<'a, AddrSpace>,
    retired: SecondaryRetired,
    _drain: Option<Drain<'a>>,
}

impl<'a> MappingGuard<'a> {
    fn new(mappings: MutexGuard<'a, AddrSpace>, drain: Option<Drain<'a>>) -> Self {
        Self {
            mappings,
            retired: SecondaryRetired::default(),
            _drain: drain,
        }
    }
}

impl Deref for MappingGuard<'_> {
    type Target = AddrSpace;

    fn deref(&self) -> &AddrSpace {
        &self.mappings
    }
}

impl DerefMut for MappingGuard<'_> {
    fn deref_mut(&mut self) -> &mut AddrSpace {
        &mut self.mappings
    }
}

impl Drop for MappingGuard<'_> {
    fn drop(&mut self) {
        // Failed or incomplete shootdowns leave the batch parked on MM.
        // The guard completing the last acknowledgement drains it instead.
        if !self.mappings.secondary_retired.is_empty() && self.mappings.secondary_ready() {
            self.retired = core::mem::take(&mut self.mappings.secondary_retired);
        }
    }
}

/// Held across exactly one complete hardware interval, including invalidation and
/// unload. An exit from guest mode alone cannot release this permit.
pub(crate) struct SecondaryInterval<'a> {
    runner: &'a SecondaryExecution,
    pin: &'a MmPin,
    _interval: MutexGuard<'a, ()>,
}

impl SecondaryInterval<'_> {
    /// Called by Loaded::enter after publishing the pinned CPU, including
    /// before each attempted internal reentry. Writers keep admission closed
    /// until they have observed the interval unlock and published the change.
    pub(crate) fn interrupted(&self) -> bool {
        self.pin.state() != MmState::Live
            || self.pin.0.aspace.draining.load(Ordering::Acquire) != 0
            || self.runner.interrupted.swap(false, Ordering::AcqRel)
    }
}

impl MmPin {
    /// Recheck after acquiring the mapping lock. An existing pin can outlive
    /// its last user and a fault may have slept while the MM was retired.
    pub(crate) fn lock_secondary(&self) -> StarryResult<MappingGuard<'_>> {
        let mappings = self.lock();
        if self.state() != MmState::Live || !mappings.secondary_ready() {
            return Err(Errno::EAGAIN.into());
        }
        Ok(mappings)
    }

    pub(crate) fn secondary_interval<'a>(
        &'a self,
        runner: &'a SecondaryExecution,
    ) -> StarryResult<SecondaryInterval<'a>> {
        runner.check_mm(self)?;
        let access = &self.0.aspace;
        loop {
            let mappings = access.mappings.lock();
            if self.state() != MmState::Live || !mappings.secondary_ready() {
                return Err(Errno::EAGAIN.into());
            }
            if access.draining.load(Ordering::Acquire) == 0 {
                let interval = runner.interval.try_lock().ok_or(Errno::EBUSY)?;
                return Ok(SecondaryInterval {
                    runner,
                    pin: self,
                    _interval: interval,
                });
            }
            drop(mappings);
            access
                .ready
                .try_wait_until(|| access.draining.load(Ordering::Acquire) == 0)
                .map_err(|_| Errno::EAGAIN)?;
        }
    }
}
