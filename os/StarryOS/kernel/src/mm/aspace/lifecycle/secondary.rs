//! MM admission and completion of secondary address-space users.
//! Each VM can enter independently. A writer closes admission before dropping
//! the MM lock to wait for the previous hardware owners.

use alloc::sync::{Arc, Weak};
use core::{
    ops::{Deref, DerefMut},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use ax_runtime::task::sync::WaitQueue;
use axvm_execution::{GuestMode, VcpuRunResult};

use super::{AddrSpace, MmPin, MmState};
use crate::{
    Errno, StarryResult,
    mm::{AddressSpaceId, SecondaryMappings, SecondaryRetired},
    sync::{Mutex, MutexGuard},
};

/// Registered by MM, owned by one VM. A VM cannot use another MM's permit.
pub(crate) struct SecondaryExecution {
    space: AddressSpaceId,
    pub(in crate::mm) owner: Weak<dyn SecondaryMappings>,
    interval: Mutex<()>,
    interrupted: AtomicBool,
    mode: GuestMode,
}

impl SecondaryExecution {
    pub(in crate::mm) fn new(space: AddressSpaceId, owner: Weak<dyn SecondaryMappings>) -> Self {
        Self {
            space,
            owner,
            interval: Mutex::new(()),
            interrupted: AtomicBool::new(false),
            mode: GuestMode::new(),
        }
    }

    pub(crate) fn check_mm(&self, pin: &MmPin) -> StarryResult {
        if pin.id() != self.space || self.owner.strong_count() == 0 {
            return Err(Errno::EIO.into());
        }
        Ok(())
    }

    pub(crate) fn kick(&self) {
        self.interrupted.store(true, Ordering::Release);
        if let Some(cpu) = self.mode.request_exit(ax_hal::percpu::this_cpu_id())
            && let Err(error) = ax_runtime::irq::notify_cpu(cpu)
        {
            // Keep admission closed. Only the owner's unlock confirms retirement.
            warn!("cannot notify secondary MM user on CPU {cpu}: {error:?}");
        }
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

    pub(super) fn owned_by_current(&self) -> bool {
        // SAFETY: query ownership only. The Arc keeps the mutex live.
        unsafe { self.mappings.raw() }.is_owned_by_current()
    }

    /// The entrant releases its interval without ever reacquiring MM. No MM,
    /// page-table or EPT lock is held while sending an IPI or awaiting unload.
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
            runner.kick();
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

/// Held across exactly one complete hardware interval, including INVEPT and
/// unload. An exit from guest mode alone cannot release this permit.
pub(crate) struct SecondaryInterval<'a> {
    runner: &'a SecondaryExecution,
    _interval: MutexGuard<'a, ()>,
}

impl SecondaryInterval<'_> {
    pub(crate) fn run<T>(
        &self,
        operation: impl FnOnce() -> StarryResult<T>,
    ) -> StarryResult<VcpuRunResult<T>> {
        self.runner
            .mode
            .enter(ax_hal::percpu::this_cpu_id(), || {
                self.runner.interrupted.swap(false, Ordering::AcqRel)
            })
            .run(|| false, |_| operation())
    }
}

impl MmPin {
    pub(crate) fn secondary_interval<'a>(
        &'a self,
        runner: &'a Arc<SecondaryExecution>,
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
