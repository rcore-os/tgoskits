//! Static CPU domains and scheduler-owned exclusive placement.

use core::sync::atomic::Ordering;

use super::*;
use crate::atomic::AtomicU64;

#[derive(Debug)]
pub(super) struct CpuPartitionTable {
    pub(super) shared: Arc<RootDomain>,
    pub(super) shared_affinity: CpuSet,
    pub(super) housekeeping: CpuSet,
    by_cpu: Vec<Arc<RootDomain>>,
    exclusive: Vec<Option<Arc<ExclusiveCpuSlot>>>,
}

impl CpuPartitionTable {
    pub(super) fn new(
        config: TaskSystemConfig,
        cpus: &[Arc<CpuRemote>],
    ) -> Result<Self, TaskError> {
        let mask = config.exclusive_cpu_pool();
        let mut shared_affinity = CpuSet::try_all(config.cpu_count())?;
        for remote in cpus {
            if cpu_selected(mask, remote.owner()) {
                shared_affinity.remove(remote.owner());
            }
        }
        if shared_affinity.count() == 0 {
            return Err(TaskError::InvalidConfiguration);
        }
        let mut housekeeping = shared_affinity.try_clone()?;
        if config.housekeeping_cpus() != 0 {
            for remote in cpus {
                if !cpu_selected(config.housekeeping_cpus(), remote.owner()) {
                    housekeeping.remove(remote.owner());
                }
            }
        }
        if housekeeping.count() == 0 {
            return Err(TaskError::InvalidConfiguration);
        }
        let shared = Arc::new(RootDomain::new(
            config,
            cpus.iter()
                .filter(|remote| shared_affinity.contains(remote.owner()))
                .cloned()
                .collect(),
        ));
        let exclusive_config = config
            .exclusive_rt_bandwidth()
            .map_or(config, |(period, runtime)| {
                config.with_rt_bandwidth(period, runtime)
            });
        let mut by_cpu = crate::thread::allocation::try_vec(cpus.len())?;
        let mut exclusive = crate::thread::allocation::try_vec(cpus.len())?;
        for remote in cpus {
            let cpu = remote.owner();
            if shared_affinity.contains(cpu) {
                by_cpu.push(Arc::clone(&shared));
                exclusive.push(None);
            } else {
                by_cpu.push(Arc::new(RootDomain::new(
                    exclusive_config,
                    alloc::vec![Arc::clone(remote)],
                )));
                exclusive.push(Some(crate::thread::allocation::try_arc(
                    ExclusiveCpuSlot {
                        cpu,
                        lease: PreemptTicketLock::new(None),
                    },
                )?));
            }
        }
        Ok(Self {
            shared,
            shared_affinity,
            housekeeping,
            by_cpu,
            exclusive,
        })
    }

    pub(super) fn domain(&self, cpu: CpuId) -> &RootDomain {
        &self.by_cpu[cpu.as_usize()]
    }

    fn exclusive_slot(&self, cpu: CpuId) -> Option<&Arc<ExclusiveCpuSlot>> {
        self.exclusive.get(cpu.as_usize())?.as_ref()
    }

    pub(super) fn contains_lease(&self, cpu: CpuId) -> bool {
        self.exclusive_slot(cpu)
            .is_some_and(|slot| slot.lease.lock().is_some())
    }

    pub(super) fn owns_permit(&self, permit: &ExclusiveThreadPermit) -> bool {
        self.exclusive_slot(permit.cpu())
            .is_some_and(|slot| Arc::ptr_eq(slot, &permit.slot))
    }
}

fn cpu_selected(mask: u128, cpu: CpuId) -> bool {
    cpu.as_u32() < u128::BITS && (mask >> cpu.as_u32()) & 1 != 0
}

#[derive(Debug)]
struct ExclusiveCpuSlot {
    cpu: CpuId,
    lease: PreemptTicketLock<Option<Arc<ExclusiveClaim>>>,
}

#[derive(Debug)]
struct ExclusiveClaim {
    // A permit retains its lease allocation, so its identity cannot be reused
    // as a later lease generation while any permit is live.
    stage: AtomicU64,
}

impl ExclusiveClaim {
    const AVAILABLE: u64 = 0;
    const ISSUED: u64 = u64::MAX;

    fn transition(&self, before: u64, after: u64) -> Result<(), TaskError> {
        self.stage
            .compare_exchange(before, after, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| ())
            .map_err(|_| TaskError::ThreadBusy)
    }
}

/// Exclusive reservation for one logical CPU in a scheduler's configured pool.
///
/// Parking and thread retirement preserve the CPU reservation. The owner must
/// explicitly release the lease after all external work has quiesced.
#[derive(Debug)]
#[must_use]
pub struct ExclusiveCpuLease {
    slot: Arc<ExclusiveCpuSlot>,
    claim: Arc<ExclusiveClaim>,
}

impl ExclusiveCpuLease {
    /// Returns the scheduler's logical CPU number.
    pub fn cpu(&self) -> CpuId {
        self.slot.cpu
    }

    /// Issues the one permit allowed by this reservation.
    pub fn permit(&self) -> Result<ExclusiveThreadPermit, TaskError> {
        crate::runtime::context::validate_task_context()?;
        let owner = self.slot.lease.lock();
        if !owner
            .as_ref()
            .is_some_and(|owner| Arc::ptr_eq(owner, &self.claim))
        {
            return Err(TaskError::InvalidConfiguration);
        }
        self.claim
            .transition(ExclusiveClaim::AVAILABLE, ExclusiveClaim::ISSUED)?;
        Ok(ExclusiveThreadPermit {
            slot: Arc::clone(&self.slot),
            claim: Arc::clone(&self.claim),
            thread: None,
        })
    }

    /// Releases an unused reservation after its external work has quiesced.
    ///
    /// A permit awaiting creation or a registered thread keeps the lease busy.
    pub fn release(&self) -> Result<(), TaskError> {
        crate::runtime::context::validate_task_context()?;
        let mut owner = self.slot.lease.lock();
        if !owner
            .as_ref()
            .is_some_and(|owner| Arc::ptr_eq(owner, &self.claim))
        {
            return Err(TaskError::InvalidConfiguration);
        }
        // A permit can announce its return before its Arc fields are dropped.
        // Retain the lease until that destructor no longer holds a reference.
        if self.claim.stage.load(Ordering::Acquire) != ExclusiveClaim::AVAILABLE
            || Arc::strong_count(&self.claim) != 2
        {
            return Err(TaskError::ThreadBusy);
        }
        *owner = None;
        Ok(())
    }
}

/// Move-only permission to create one thread on a leased CPU.
#[derive(Debug)]
#[must_use]
pub struct ExclusiveThreadPermit {
    slot: Arc<ExclusiveCpuSlot>,
    claim: Arc<ExclusiveClaim>,
    thread: Option<ThreadId>,
}

impl ExclusiveThreadPermit {
    pub(super) fn cpu(&self) -> CpuId {
        self.slot.cpu
    }

    pub(super) fn bind(&mut self, thread: ThreadId) {
        let identity = thread.as_u64();
        assert_ne!(identity, ExclusiveClaim::AVAILABLE);
        assert_ne!(identity, ExclusiveClaim::ISSUED);
        self.claim
            .transition(ExclusiveClaim::ISSUED, identity)
            .expect("issued permit is uniquely owned by thread creation");
        self.thread = Some(thread);
    }
}

impl Drop for ExclusiveThreadPermit {
    fn drop(&mut self) {
        self.claim
            .transition(
                self.thread.map_or(ExclusiveClaim::ISSUED, ThreadId::as_u64),
                ExclusiveClaim::AVAILABLE,
            )
            .expect("only the owned permit can return a lease claim");
    }
}

impl TaskSystem {
    /// Acquires a lease for an online CPU in the statically configured pool.
    ///
    /// The caller must retain the returned lease until execution and all
    /// platform or device ownership associated with it have been retired.
    pub fn lease_exclusive_cpu(&self, cpu: CpuId) -> Result<ExclusiveCpuLease, TaskError> {
        crate::runtime::context::validate_task_context()?;
        let lease = self.prepare_exclusive_lease(cpu)?;
        self.publish_exclusive_leases(core::slice::from_ref(&lease))?;
        Ok(lease)
    }

    /// Returns the configured pool of logical exclusive CPUs.
    pub const fn exclusive_cpu_pool(&self) -> u128 {
        self.config.exclusive_cpu_pool()
    }

    /// Acquires one lease per requested CPU in the supplied order.
    ///
    /// Every CPU must be distinct, online and in the exclusive pool. Failure
    /// leaves all existing reservations in place and publishes no new lease.
    pub fn lease_exclusive_cpus(
        &self,
        cpus: &[CpuId],
    ) -> Result<Vec<ExclusiveCpuLease>, TaskError> {
        crate::runtime::context::validate_task_context()?;
        let mut leases = crate::thread::allocation::try_vec(cpus.len())?;
        let mut selected = 0_u128;
        for &cpu in cpus {
            let lease = self.prepare_exclusive_lease(cpu)?;
            // Preparing a lease proves the CPU belongs to the 128-bit pool.
            let bit = 1_u128 << cpu.as_u32();
            if selected & bit != 0 {
                return Err(TaskError::InvalidConfiguration);
            }
            selected |= bit;
            leases.push(lease);
        }
        self.publish_exclusive_leases(&leases)?;
        Ok(leases)
    }

    fn prepare_exclusive_lease(&self, cpu: CpuId) -> Result<ExclusiveCpuLease, TaskError> {
        let slot = self
            .partitions
            .exclusive_slot(cpu)
            .ok_or(TaskError::InvalidCpu(cpu.as_u32()))?;
        let claim = crate::thread::allocation::try_arc(ExclusiveClaim {
            stage: AtomicU64::new(ExclusiveClaim::AVAILABLE),
        })?;
        Ok(ExclusiveCpuLease {
            slot: Arc::clone(slot),
            claim,
        })
    }

    fn publish_exclusive_leases(&self, leases: &[ExclusiveCpuLease]) -> Result<(), TaskError> {
        // Hotplug and all lease acquisitions share the registry boundary. A
        // release can clear an occupied slot, while only this transaction
        // can make an empty slot occupied.
        let _state = self.state.lock();
        for lease in leases {
            if self.cpu_remote(lease.cpu()).is_none() {
                return Err(TaskError::CpuOffline(lease.cpu().as_u32()));
            }
            if lease.slot.lease.lock().is_some() {
                return Err(TaskError::ThreadBusy);
            }
        }
        for lease in leases {
            let mut owner = lease.slot.lease.lock();
            debug_assert!(owner.is_none());
            *owner = Some(Arc::clone(&lease.claim));
        }
        Ok(())
    }
}
