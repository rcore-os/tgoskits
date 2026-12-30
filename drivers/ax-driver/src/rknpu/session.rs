use alloc::{
    boxed::Box,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    mem,
    num::NonZeroUsize,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::Duration,
};

use ax_sync::Mutex;
use ax_task::time::{
    MonotonicDeadline, MonotonicInstant,
    timer::{KernelTimerAction, register_restartable_kernel_timer},
};
use dma_api::{
    DeviceDma, DmaAccessError, DmaAccessPool, DmaAddr, DmaDirection, DmaError, DmaMapping,
    DmaSegment, PublishedBatch,
};
use log::{info, warn};
use rockchip_npu::{Rknpu, RknpuError, RknpuTask, ioctrl::RknpuSubmit};

use super::Error;
use crate::rockchip_iommu::RockchipIommuDomain;

// Bound admission as well as lease retention: a raw submit must cover the
// entire live registry, even if different files registered those mappings.
const MAX_REGISTRATIONS: NonZeroUsize = NonZeroUsize::new(4096).unwrap();
const LATE_POLL_INTERVAL: Duration = Duration::from_millis(1);
const LATE_COMPLETION_GRACE: Duration = Duration::from_secs(1);
const RAW_ACCESS: DmaDirection = DmaDirection::Bidirectional;

/// One retained, registered DMA view of a shared buffer.
pub struct RegisteredBuffer {
    mapping: Option<DmaMapping>,
    segment: DmaSegment,
    released: Arc<AtomicBool>,
    stats: Arc<SessionStats>,
}

struct Registration {
    view: Weak<RegisteredBuffer>,
    // Weak::upgrade can already fail while the mapping's destructor is still
    // removing translations. Admit no raw DMA during that window.
    released: Arc<AtomicBool>,
}

struct InFlight {
    batch: Option<PublishedBatch>,
    buffers: Vec<Arc<RegisteredBuffer>>,
}

#[derive(Default)]
struct SessionStats {
    mapping_candidates: AtomicUsize,
    registered: AtomicUsize,
    live: AtomicUsize,
    peak: AtomicUsize,
    submissions: AtomicUsize,
}

pub(super) struct Session {
    pub(super) core: Rknpu,
    pub(super) dma: DeviceDma,
    iommu: Option<Arc<RockchipIommuDomain>>,
    pool: DmaAccessPool,
    registrations: Vec<Registration>,
    inflight: Option<InFlight>,
    stats: Arc<SessionStats>,
}

impl RegisteredBuffer {
    /// Returns the address to encode in NPU commands, not a CPU address.
    pub fn dma_addr(&self) -> DmaAddr {
        self.segment.addr
    }

    /// Returns the exact accessible byte length of this view.
    pub fn len(&self) -> usize {
        self.segment.len.get()
    }

    /// This view is never empty.
    pub const fn is_empty(&self) -> bool {
        false
    }

    fn mapping(&self) -> &DmaMapping {
        self.mapping
            .as_ref()
            .expect("live registration has a mapping")
    }
}

impl Drop for RegisteredBuffer {
    fn drop(&mut self) {
        // The registry must not forget a view until address teardown returns.
        if let Some(mapping) = self.mapping.take() {
            drop(mapping);
            self.stats.release();
            self.released.store(true, Ordering::Release);
        }
    }
}

impl Session {
    pub(super) fn new(
        core: Rknpu,
        dma: DeviceDma,
        iommu: Option<Arc<RockchipIommuDomain>>,
    ) -> Result<Self, DmaError> {
        let pool = DmaAccessPool::new(dma.clone(), MAX_REGISTRATIONS)?;
        Ok(Self {
            core,
            dma,
            iommu,
            pool,
            registrations: Vec::new(),
            inflight: None,
            stats: Arc::try_new(SessionStats::default()).map_err(|_| DmaError::NoMemory)?,
        })
    }

    pub(super) fn check_admission(&mut self) -> Result<(), Error> {
        if self.pool.is_closed() {
            return Err(Error::Quarantined);
        }
        self.check_iommu()?;
        if self.inflight.is_some() {
            return Err(Error::Busy);
        }
        Ok(())
    }

    pub(super) fn register(
        &mut self,
        mapping: &mut Option<DmaMapping>,
        snapshot: &mut Vec<Arc<RegisteredBuffer>>,
    ) -> Result<Arc<RegisteredBuffer>, Error> {
        let candidate = mapping.as_ref().ok_or(Error::InvalidData)?;
        if candidate.is_quarantined() {
            return Err(Error::Quarantined);
        }
        let segment = self.registration_segment(candidate)?;
        self.stats
            .mapping_candidates
            .fetch_add(1, Ordering::Relaxed);
        snapshot_registrations(&mut self.registrations, snapshot)?;
        self.check_iommu()?;

        for existing in snapshot {
            if !existing.mapping().shares_access_gate(candidate) {
                continue;
            }
            // Identity of a gate alone does not establish equal bounds,
            // permissions or device-visible bytes.
            if existing.segment == segment {
                if existing.mapping().is_quarantined() {
                    return Err(Error::Quarantined);
                }
                return Ok(existing.clone());
            }
            return Err(Error::Busy);
        }
        if self.registrations.len() == MAX_REGISTRATIONS.get() {
            return Err(Error::Dma(DmaAccessError::Full));
        }
        self.registrations
            .try_reserve(1)
            .map_err(|_| Error::NoMemory)?;
        let released = Arc::try_new(AtomicBool::new(false)).map_err(|_| Error::NoMemory)?;
        let mut view = Arc::try_new(RegisteredBuffer {
            mapping: None,
            segment,
            released: released.clone(),
            stats: self.stats.clone(),
        })
        .map_err(|_| Error::NoMemory)?;
        // Leave the candidate with the caller until the registration's own
        // allocations have succeeded; rejection drops it outside this lock.
        Arc::get_mut(&mut view)
            .expect("new registration is unique")
            .mapping = mapping.take();
        self.registrations.push(Registration {
            view: Arc::downgrade(&view),
            released,
        });
        self.stats.register();
        Ok(view)
    }

    pub(super) unsafe fn submit(
        &mut self,
        session: &Arc<Mutex<Self>>,
        args: &mut RknpuSubmit,
        tasks: &mut [RknpuTask],
        snapshot: &mut Vec<Arc<RegisteredBuffer>>,
    ) -> Result<(), Error> {
        snapshot_registrations(&mut self.registrations, snapshot)?;
        self.check_iommu()?;
        let prepared = {
            let mut requests = Vec::new();
            requests
                .try_reserve_exact(snapshot.len())
                .map_err(|_| Error::NoMemory)?;
            requests.extend(snapshot.iter().map(|view| (view.mapping(), RAW_ACCESS)));
            self.pool.prepare_batch(&requests).map_err(access_error)?
        };

        let inflight = &mut self.inflight;
        let stats = &self.stats;
        // SAFETY: the raw caller authorizes the producer, and before the
        // first command the callback transfers the entire snapshot and its
        // access batch into device-owned state. No callback touches rdrive.
        let result = unsafe {
            self.core
                .submit_rawio(args, tasks, &mut axklib::time::monotonic_nanos, || {
                    *inflight = Some(InFlight {
                        batch: Some(prepared.publish()),
                        buffers: mem::take(snapshot),
                    });
                    stats.submissions.fetch_add(1, Ordering::Relaxed);
                })
        };
        self.check_iommu()?;

        let result = result.map_err(submission_error);
        if self.inflight.is_none() {
            return result;
        }
        match result {
            Ok(()) => {
                self.retire(snapshot)?;
                Ok(())
            }
            Err(Error::TimedOut) => {
                self.arm_late_completion(session, snapshot)?;
                Err(Error::TimedOut)
            }
            Err(error) => {
                self.quarantine("unconfirmed stop after publication");
                Err(error)
            }
        }
    }

    fn check_iommu(&mut self) -> Result<(), Error> {
        if self
            .iommu
            .as_ref()
            .is_some_and(|domain| domain.check_active().is_err())
        {
            self.quarantine("IOMMU paging or fault readback");
            return Err(Error::Quarantined);
        }
        Ok(())
    }

    fn registration_segment(&self, mapping: &DmaMapping) -> Result<DmaSegment, Error> {
        // SAFETY: registration programs no hardware. Session::submit holds
        // a published batch before issuing any command that can use this view.
        let segments = unsafe { self.pool.registration_segments(mapping, RAW_ACCESS) }
            .map_err(access_error)?;
        let [segment] = segments else {
            return Err(Error::Dma(DmaAccessError::InvalidArgument(
                "NPU requires a single DMA segment",
            )));
        };
        // registration_segments already revalidates the pool's narrowed
        // device constraints (including the entire segment's address range).
        if segment.len != mapping.len() {
            return Err(Error::Dma(DmaAccessError::InvalidArgument(
                "NPU segment does not cover the logical buffer",
            )));
        }
        Ok(*segment)
    }

    fn retire(&mut self, released: &mut Vec<Arc<RegisteredBuffer>>) -> Result<(), Error> {
        let inflight = self.inflight.as_mut().ok_or(Error::Quarantined)?;
        let batch = inflight.batch.take().ok_or(Error::Quarantined)?;
        // SAFETY: only matched completion of all published chunks reaches
        // here. The IOMMU route was checked and no other publisher can run
        // under this session lock. The buffer retainers are dropped outside
        // the lock, after ownership has transferred back to the CPU.
        if let Err(error) = unsafe { self.pool.retire_batch_after_stop(batch) } {
            warn!("RK3588 NPU failed to retire DMA batch: {error}");
            self.quarantine("access retirement failed");
            return Err(Error::Quarantined);
        }
        *released = mem::take(&mut inflight.buffers);
        self.inflight = None;
        Ok(())
    }

    fn arm_late_completion(
        &mut self,
        session: &Arc<Mutex<Self>>,
        released: &mut Vec<Arc<RegisteredBuffer>>,
    ) -> Result<(), Error> {
        match self.core.reap_submission() {
            Ok(()) => {
                self.check_iommu()?;
                return self.retire(released);
            }
            Err(RknpuError::DeviceBusy) => {}
            Err(_) => {
                self.quarantine("unconfirmed completion at submit timeout");
                return Err(Error::Quarantined);
            }
        }
        let Some(now) = MonotonicInstant::from_nanos(axklib::time::monotonic_nanos()) else {
            self.quarantine("late completion clock unavailable");
            return Err(Error::Quarantined);
        };
        let deadline = now.deadline_after(LATE_COMPLETION_GRACE);
        let session = session.clone();
        let Ok(callback) =
            Box::try_new(move |expired_at| poll_late_completion(&session, expired_at, deadline))
        else {
            self.quarantine("late completion callback allocation failed");
            return Err(Error::Quarantined);
        };
        let timer =
            register_restartable_kernel_timer(now.deadline_after(LATE_POLL_INTERVAL), callback);
        if let Err(error) = timer {
            warn!("RK3588 NPU could not schedule late completion: {error}");
            self.quarantine("late completion timer unavailable");
            return Err(Error::Quarantined);
        }
        Ok(())
    }

    fn quarantine(&mut self, reason: &str) {
        if self.pool.is_closed() {
            return;
        }
        self.pool.quarantine();
        warn!(
            "RK3588 NPU DMA quarantined: {reason}; retained_registrations={}",
            self.inflight
                .as_ref()
                .map_or(0, |batch| batch.buffers.len())
        );
        if let Some(domain) = &self.iommu {
            let quarantined = domain.is_quarantined();
            for status in domain.bank_statuses() {
                if status.has_fault() || quarantined {
                    warn!(
                        "RK3588 NPU {reason} error=Quarantined quarantined={quarantined} \
                         mmu_bank={} paging={} fault_active={} is_write={} bus_error={} \
                         fault_addr={:#010x} status={:#010x} rawstat={:#x}",
                        status.index,
                        status.paging_enabled(),
                        status.page_fault_active(),
                        status.fault_is_write(),
                        status.bus_error(),
                        status.fault_addr,
                        status.status,
                        status.int_rawstat
                    );
                }
            }
        }
    }
}

impl SessionStats {
    fn register(&self) {
        self.registered.fetch_add(1, Ordering::Relaxed);
        let live = self.live.fetch_add(1, Ordering::Relaxed) + 1;
        self.peak.fetch_max(live, Ordering::Relaxed);
    }

    fn release(&self) {
        if self.live.fetch_sub(1, Ordering::AcqRel) == 1 {
            info!(
                "RK3588 NPU DMA mapping_candidates_total={} registrations_total={} \
                 pool_creations=1 registrations_peak={} registrations_live=0 submissions_total={}",
                self.mapping_candidates.load(Ordering::Relaxed),
                self.registered.load(Ordering::Relaxed),
                self.peak.load(Ordering::Relaxed),
                self.submissions.load(Ordering::Relaxed)
            );
        }
    }
}

fn snapshot_registrations(
    registrations: &mut Vec<Registration>,
    out: &mut Vec<Arc<RegisteredBuffer>>,
) -> Result<(), Error> {
    registrations.retain(|reg| !reg.released.load(Ordering::Acquire));
    out.try_reserve_exact(registrations.len())
        .map_err(|_| Error::NoMemory)?;
    for registration in registrations.iter() {
        if let Some(view) = registration.view.upgrade() {
            out.push(view);
        } else if !registration.released.load(Ordering::Acquire) {
            // A file or the previous batch is dropping the last view.
            // Its old device address may still be reachable until unmap.
            return Err(Error::Busy);
        }
    }
    Ok(())
}

fn poll_late_completion(
    session: &Mutex<Session>,
    expired_at: MonotonicInstant,
    deadline: MonotonicDeadline,
) -> KernelTimerAction {
    let now = MonotonicInstant::from_nanos(axklib::time::monotonic_nanos()).unwrap_or(expired_at);
    let mut released = Vec::new();
    let mut state = session.lock();
    if state.inflight.is_none() || state.pool.is_closed() || state.check_iommu().is_err() {
        return KernelTimerAction::Complete;
    }
    match state.core.reap_submission() {
        Ok(()) => {
            if state.check_iommu().is_ok() && state.retire(&mut released).is_ok() {
                info!("RK3588 NPU retired DMA batch after late completion");
            }
            KernelTimerAction::Complete
        }
        Err(RknpuError::DeviceBusy) if !now.reached(deadline) => {
            KernelTimerAction::Rearm(now.deadline_after(LATE_POLL_INTERVAL).min(deadline))
        }
        Err(_) => {
            state.quarantine("late completion could not confirm stop");
            KernelTimerAction::Complete
        }
    }
}

fn access_error(error: DmaAccessError) -> Error {
    match error {
        DmaAccessError::Busy => Error::Busy,
        DmaAccessError::Dma(DmaError::NoMemory) => Error::NoMemory,
        DmaAccessError::Quarantined
        | DmaAccessError::RetirementFailed
        | DmaAccessError::Dma(DmaError::UnmapFailed) => Error::Quarantined,
        error => Error::Dma(error),
    }
}

fn submission_error(error: RknpuError) -> Error {
    match error {
        RknpuError::DeviceBusy => Error::Busy,
        RknpuError::OutOfMemory => Error::NoMemory,
        RknpuError::Timeout => Error::TimedOut,
        RknpuError::TaskError | RknpuError::HardwareFault => Error::Quarantined,
        RknpuError::NotSupported => Error::NotSupported,
        _ => Error::InvalidData,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_weak_view_is_not_pruned_before_address_teardown() {
        let released = Arc::new(AtomicBool::new(false));
        let mut registry = Vec::new();
        registry.push(Registration {
            view: Weak::new(),
            released: released.clone(),
        });
        let mut snapshot = Vec::new();

        // The last strong reference is gone, but its destructor has not yet
        // confirmed that it removed the device address.
        assert!(matches!(
            snapshot_registrations(&mut registry, &mut snapshot),
            Err(Error::Busy)
        ));
        assert_eq!(registry.len(), 1);

        released.store(true, Ordering::Release);
        assert!(snapshot_registrations(&mut registry, &mut snapshot).is_ok());
        assert!(registry.is_empty());
        assert!(snapshot.is_empty());
    }
}
