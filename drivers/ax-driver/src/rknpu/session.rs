use alloc::{
    boxed::Box,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    mem,
    num::NonZeroUsize,
    sync::atomic::{AtomicU8, AtomicUsize, Ordering},
    time::Duration,
};

use ax_sync::Mutex;
use ax_task::time::{
    MonotonicDeadline, MonotonicInstant,
    timer::{KernelTimerAction, register_restartable_kernel_timer},
};
use dma_api::{
    BackingQuarantine, DeviceDma, DmaAccessError, DmaAccessPool, DmaAddr, DmaDirection, DmaError,
    DmaMapping, DmaSegment, PublishedBatch, RetireBatchError,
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
const REG_LIVE: u8 = 0;
const REG_RELEASED: u8 = 1;
const REG_QUARANTINED: u8 = 2;

/// One retained, registered DMA view of a shared buffer.
pub struct RegisteredBuffer {
    mapping: Option<DmaMapping>,
    segment: DmaSegment,
    state: Arc<AtomicU8>,
    stats: Arc<SessionStats>,
}

struct Registration {
    view: Weak<RegisteredBuffer>,
    // Weak::upgrade can already fail while the mapping's destructor is still
    // removing translations. Admit no raw DMA until state becomes RELEASED.
    state: Arc<AtomicU8>,
    // Weak quarantine handle so a domain fault isolates idle registrations too
    // without keeping their pages alive.
    gate: BackingQuarantine,
}

struct InFlight {
    batch: Option<PublishedBatch>,
    retirement_error: Option<RetireBatchError>,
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
    snapshot_storage: Vec<Arc<RegisteredBuffer>>,
    inflight: Option<InFlight>,
    binds: BindAdmission,
    stats: Arc<SessionStats>,
}

/// Binds, registers, and tears down any unaccepted mapping on `Session` without
/// holding the session lock across binding or external destructors.
pub(super) fn register_mapping_with(
    session: &Mutex<Session>,
    bind: impl FnOnce(&DeviceDma) -> Result<DmaMapping, DmaAccessError>,
) -> Result<Arc<RegisteredBuffer>, Error> {
    run_bind_and_register(
        session,
        Session::begin_bind,
        Session::register_bound,
        Session::finish_bind,
        bind,
    )
}

fn run_bind_and_register<S, V>(
    session: &Mutex<S>,
    begin: fn(&mut S) -> Result<DeviceDma, Error>,
    register: RegisterFn<S, V>,
    finish: fn(&mut S, Option<&str>),
    bind: impl FnOnce(&DeviceDma) -> Result<DmaMapping, DmaAccessError>,
) -> Result<V, Error> {
    let dma = begin(&mut *session.try_lock().ok_or(Error::Busy)?)?;
    // Declare the guard first so unwind always tears down any owned mapping
    // before releasing the pending-bind exclusion and quarantining the session.
    let mut guard = BindGuard {
        session,
        active: true,
        quarantine_reason: Some("binding panicked before registration"),
        finish,
    };
    let mut mapping = match bind(&dma) {
        Ok(mapping) => Some(mapping),
        Err(error) => {
            guard.quarantine_reason = matches!(error, DmaAccessError::Dma(DmaError::UnmapFailed))
                .then_some("binding rollback failed");
            drop(guard);
            return Err(access_error(error));
        }
    };
    let mut snapshot = Vec::new();
    // Only short admission checks, registration, and metadata queries can hold
    // `session` while `binds.pending > 0`, so blocking here cannot wait on a
    // hardware submission or re-enter the backing mutex.
    let register_result = {
        let mut state = session.lock();
        let result = register(&mut state, &mut mapping, &mut snapshot);
        if result.is_ok() && mapping.is_none() {
            // Publish the new REG_LIVE entry before clearing binds.pending.
            finish(&mut state, None);
            guard.active = false;
        }
        result
    };
    // Drop temporary snapshot references outside the session lock.
    drop(snapshot);
    let Some(unused) = mapping else {
        return register_result;
    };
    // Keep submission excluded until the unused candidate is unmapped.
    let gate = unused.quarantine_handle();
    let was_quarantined = gate.is_quarantined();
    drop(unused);
    let newly_quarantined = !was_quarantined && gate.is_quarantined();
    guard.quarantine_reason = newly_quarantined.then_some("rejected binding teardown failed");
    drop(guard);
    if newly_quarantined {
        return Err(Error::Quarantined);
    }
    register_result
}

type RegisterFn<S, V> =
    fn(&mut S, &mut Option<DmaMapping>, &mut Vec<Arc<RegisteredBuffer>>) -> Result<V, Error>;

struct BindGuard<'a, S> {
    session: &'a Mutex<S>,
    active: bool,
    quarantine_reason: Option<&'static str>,
    finish: fn(&mut S, Option<&str>),
}

impl<S> Drop for BindGuard<'_, S> {
    fn drop(&mut self) {
        if self.active {
            (self.finish)(&mut *self.session.lock(), self.quarantine_reason);
        }
    }
}

/// Shared admission state excluding raw submission while bindings install,
/// await registration, or tear down outside the session lock.
#[derive(Default)]
struct BindAdmission {
    pending: usize,
    quarantined: bool,
}

impl BindAdmission {
    fn check_submit(&self) -> Result<(), Error> {
        if self.quarantined {
            return Err(Error::Quarantined);
        }
        if self.pending != 0 {
            return Err(Error::Busy);
        }
        Ok(())
    }

    fn begin(&mut self) -> Result<(), Error> {
        if self.quarantined {
            return Err(Error::Quarantined);
        }
        let next = self.pending.checked_add(1).ok_or(Error::Busy)?;
        self.pending = next;
        Ok(())
    }

    fn finish(&mut self, quarantine: bool) {
        if quarantine {
            self.quarantined = true;
        }
        debug_assert!(self.pending > 0);
        self.pending = self.pending.saturating_sub(1);
    }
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
        // The registry must not forget a view until address teardown returns,
        // and a quarantined teardown must never publish RELEASED.
        if let Some(mapping) = self.mapping.take() {
            let gate = mapping.quarantine_handle();
            drop(mapping);
            self.stats.release();
            let next = if gate.is_quarantined() {
                REG_QUARANTINED
            } else {
                REG_RELEASED
            };
            let _ =
                self.state
                    .compare_exchange(REG_LIVE, next, Ordering::AcqRel, Ordering::Acquire);
        }
    }
}

impl Session {
    pub(super) fn new(
        core: Rknpu,
        dma: DeviceDma,
        iommu: Option<Arc<RockchipIommuDomain>>,
    ) -> Result<Self, DmaError> {
        // Admission permits a single submission, with one input per registration.
        let pool = DmaAccessPool::new_with_limits(
            dma.clone(),
            MAX_REGISTRATIONS,
            MAX_REGISTRATIONS,
            NonZeroUsize::MIN,
        )?;
        Ok(Self {
            core,
            dma,
            iommu,
            pool,
            registrations: Vec::new(),
            snapshot_storage: Vec::new(),
            inflight: None,
            binds: BindAdmission::default(),
            stats: Arc::try_new(SessionStats::default()).map_err(|_| DmaError::NoMemory)?,
        })
    }

    pub(super) fn check_submit_admission(&mut self) -> Result<(), Error> {
        self.check_admission()?;
        self.binds.check_submit()
    }

    pub(super) fn check_admission(&mut self) -> Result<(), Error> {
        if self.pool.is_closed() || self.binds.quarantined {
            return Err(Error::Quarantined);
        }
        self.check_iommu()?;
        if self.inflight.is_some() {
            return Err(Error::Busy);
        }
        Ok(())
    }

    fn begin_bind(&mut self) -> Result<DeviceDma, Error> {
        self.check_admission()?;
        self.binds.begin()?;
        Ok(self.dma.clone())
    }

    fn finish_bind(&mut self, quarantine_reason: Option<&str>) {
        if let Some(reason) = quarantine_reason {
            self.quarantine(reason);
        }
        self.binds.finish(quarantine_reason.is_some());
    }

    fn register_bound(
        &mut self,
        mapping: &mut Option<DmaMapping>,
        snapshot: &mut Vec<Arc<RegisteredBuffer>>,
    ) -> Result<Arc<RegisteredBuffer>, Error> {
        self.check_admission()?;
        let candidate = mapping.as_ref().ok_or(Error::InvalidData)?;
        if candidate.is_quarantined() {
            return Err(Error::Quarantined);
        }
        if !candidate.is_unique() {
            return Err(Error::Busy);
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
        let gate = candidate.quarantine_handle();
        let state = Arc::try_new(AtomicU8::new(REG_LIVE)).map_err(|_| Error::NoMemory)?;
        let mut view = Arc::try_new(RegisteredBuffer {
            mapping: None,
            segment,
            state: state.clone(),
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
            state,
            gate,
        });
        self.stats.register();
        Ok(view)
    }

    pub(super) fn lend_snapshot_storage(&mut self, empty: &mut Vec<Arc<RegisteredBuffer>>) {
        debug_assert!(empty.is_empty());
        mem::swap(&mut self.snapshot_storage, empty);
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
        let prepared = self
            .pool
            .prepare_batch_iter(snapshot.iter().map(|view| (view.mapping(), RAW_ACCESS)))
            .map_err(access_error)?;

        let (result, publish_error) = run_publish_submit(
            prepared,
            &mut self.inflight,
            snapshot,
            &self.stats,
            |before_publish| {
                // SAFETY: the raw caller authorizes the producer, and before the
                // first command the callback transfers the entire snapshot and its
                // access batch into device-owned state. No callback touches rdrive.
                unsafe {
                    self.core.submit_rawio(
                        args,
                        tasks,
                        &mut axklib::time::monotonic_nanos,
                        before_publish,
                    )
                }
            },
        );
        self.check_iommu()?;

        let result = result.map_err(submission_error);
        if self.inflight.is_none() {
            return match publish_error {
                Some(error) => Err(access_error(error)),
                None => result,
            };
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

    pub(super) fn recycle_snapshot(
        session: &Mutex<Self>,
        mut released: Vec<Arc<RegisteredBuffer>>,
    ) {
        // Last references can tear down mappings or re-enter the driver. Only
        // recycle empty storage, and never wait for another submitter to finish.
        released.clear();
        if released.capacity() != 0
            && let Some(mut state) = session.try_lock()
            && state.snapshot_storage.capacity() < released.capacity()
        {
            mem::swap(&mut state.snapshot_storage, &mut released);
        }
    }

    fn retire(&mut self, released: &mut Vec<Arc<RegisteredBuffer>>) -> Result<(), Error> {
        let inflight = self.inflight.as_mut().ok_or(Error::Quarantined)?;
        let batch = inflight.batch.take().ok_or(Error::Quarantined)?;
        // SAFETY: only matched completion of all published chunks reaches
        // here. The IOMMU route was checked and no other publisher can run
        // under this session lock. The buffer retainers are dropped outside
        // the lock, after ownership has transferred back to the CPU.
        if let Err(error) = unsafe { self.pool.retire_batch_after_stop(batch) } {
            warn!("RK3588 NPU failed to retire DMA batch: {}", error.error());
            // Keep both the rejected token and its cause with the retained views.
            inflight.retirement_error = Some(error);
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
        self.binds.quarantined = true;
        if self.pool.is_closed() {
            return;
        }
        self.pool.quarantine_backings();
        quarantine_registrations(&self.registrations);
        warn!(
            "RK3588 NPU DMA quarantined: {reason}; retained_registrations={}",
            self.inflight
                .as_ref()
                .map_or(0, |batch| batch.buffers.len())
        );
        if let Some(domain) = &self.iommu {
            let quarantined = domain.is_quarantined();
            for status in domain.bank_statuses().into_iter().flatten() {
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

fn quarantine_registrations(registrations: &[Registration]) {
    for registration in registrations {
        if registration
            .state
            .compare_exchange(
                REG_LIVE,
                REG_QUARANTINED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            registration.gate.quarantine();
        }
    }
}

fn snapshot_registrations(
    registrations: &mut Vec<Registration>,
    out: &mut Vec<Arc<RegisteredBuffer>>,
) -> Result<(), Error> {
    // Prune and check quarantine in one pass. Do not upgrade here: quarantine
    // must win over allocation failure or an address teardown still in progress.
    let mut quarantined = false;
    registrations.retain(|reg| {
        let state = reg.state.load(Ordering::Acquire);
        if state == REG_RELEASED {
            return false;
        }
        quarantined |= state == REG_QUARANTINED || reg.gate.is_quarantined();
        true
    });
    if quarantined {
        return Err(Error::Quarantined);
    }
    out.try_reserve_exact(registrations.len())
        .map_err(|_| Error::NoMemory)?;
    for registration in registrations.iter() {
        if let Some(view) = registration.view.upgrade() {
            out.push(view);
        } else {
            let state = registration.state.load(Ordering::Acquire);
            if state == REG_QUARANTINED || registration.gate.is_quarantined() {
                return Err(Error::Quarantined);
            }
            if state != REG_RELEASED {
                // A file or the previous batch is dropping the last view.
                // Its old device address may still be reachable until unmap.
                return Err(Error::Busy);
            }
        }
    }
    Ok(())
}

fn run_publish_submit(
    prepared: dma_api::PreparedBatch<'_>,
    inflight: &mut Option<InFlight>,
    snapshot: &mut Vec<Arc<RegisteredBuffer>>,
    stats: &SessionStats,
    submit: impl FnOnce(&mut dyn FnMut() -> Result<(), RknpuError>) -> Result<(), RknpuError>,
) -> (Result<(), RknpuError>, Option<DmaAccessError>) {
    let mut prepared = Some(prepared);
    let mut publish_error = None;
    let mut publish = || {
        let Some(batch) = prepared.take() else {
            publish_error = Some(DmaAccessError::InvalidArgument("batch already published"));
            return Err(RknpuError::DmaError);
        };
        match batch.publish() {
            Ok(published) => {
                *inflight = Some(InFlight {
                    batch: Some(published),
                    retirement_error: None,
                    buffers: mem::take(snapshot),
                });
                stats.submissions.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            Err(error) => {
                publish_error = Some(error);
                Err(RknpuError::DmaError)
            }
        }
    };
    let result = submit(&mut publish);
    drop(prepared);
    (result, publish_error)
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
            drop(state);
            Session::recycle_snapshot(session, released);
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
    extern crate std;

    use std::panic::{AssertUnwindSafe, catch_unwind};

    use super::*;

    #[test]
    fn bind_and_register_excludes_submit_without_holding_lock() {
        type TestRegister = RegisterFn<BindAdmission, Option<DmaMapping>>;
        let cases: [(TestRegister, bool, bool); 3] = [
            (accept_binding, false, false),
            (reuse_binding, false, true),
            (reject_binding, true, true),
        ];
        for (register, expect_err, expect_drop) in cases {
            let binds = Arc::new(Mutex::new_initialized(BindAdmission::default()));
            let gate = Arc::new(dma_api::DmaMemoryAccess::default());
            let bind_saw_unlocked = Arc::new(AtomicU8::new(0));
            let drop_saw_unlocked = Arc::new(AtomicU8::new(0));

            let result = run_bind_and_register(
                &binds,
                begin_admission,
                register,
                finish_admission,
                |_dma| {
                    let state = binds.try_lock().expect("bind must not hold session lock");
                    assert!(matches!(state.check_submit(), Err(Error::Busy)));
                    bind_saw_unlocked.store(1, Ordering::Release);
                    drop(state);

                    let binds_for_drop = binds.clone();
                    let drop_flag = drop_saw_unlocked.clone();
                    let mapping = test_mapping_with_drop(&gate, move || {
                        let state = binds_for_drop
                            .try_lock()
                            .expect("rejected mapping teardown must not hold session lock");
                        if expect_drop {
                            assert!(matches!(state.check_submit(), Err(Error::Busy)));
                        } else {
                            assert!(state.check_submit().is_ok());
                        }
                        drop_flag.store(1, Ordering::Release);
                    });
                    Ok(mapping)
                },
            );

            assert_eq!(bind_saw_unlocked.load(Ordering::Acquire), 1);
            assert_eq!(result.is_err(), expect_err);
            assert_eq!(
                drop_saw_unlocked.load(Ordering::Acquire),
                u8::from(expect_drop)
            );
            let state = binds.lock();
            assert_eq!(state.pending, 0);
            assert!(!state.quarantined);
            assert!(state.check_submit().is_ok());
            drop(state);
            drop(result);
            assert_eq!(drop_saw_unlocked.load(Ordering::Acquire), 1);
        }
    }

    #[test]
    fn bind_and_register_quarantines_unconfirmed_failures_and_unwind() {
        let clean_fail = Mutex::new_initialized(BindAdmission::default());
        let err = run_bind_and_register(
            &clean_fail,
            begin_admission,
            accept_binding,
            finish_admission,
            |_| Err(DmaAccessError::Dma(DmaError::NoMemory)),
        );
        assert!(matches!(err, Err(Error::NoMemory)));
        let state = clean_fail.lock();
        assert_eq!(state.pending, 0);
        assert!(!state.quarantined);
        assert!(state.check_submit().is_ok());
        drop(state);

        let teardown_fail = Mutex::new_initialized(BindAdmission::default());
        let gate = Arc::new(dma_api::DmaMemoryAccess::default());
        let drop_handle = test_quarantine_handle(&gate);
        let err = run_bind_and_register(
            &teardown_fail,
            begin_admission,
            reject_binding,
            finish_admission,
            |_| {
                Ok(test_mapping_with_drop(&gate, move || {
                    drop_handle.quarantine();
                }))
            },
        );
        assert!(matches!(err, Err(Error::Quarantined)));
        let state = teardown_fail.lock();
        assert_eq!(state.pending, 0);
        assert!(state.quarantined);
        assert!(matches!(state.check_submit(), Err(Error::Quarantined)));
        drop(state);

        let rollback_fail = Mutex::new_initialized(BindAdmission::default());
        let err = run_bind_and_register(
            &rollback_fail,
            begin_admission,
            accept_binding,
            finish_admission,
            |_| Err(DmaAccessError::Dma(DmaError::UnmapFailed)),
        );
        assert!(matches!(err, Err(Error::Quarantined)));
        let state = rollback_fail.lock();
        assert_eq!(state.pending, 0);
        assert!(state.quarantined);
        drop(state);

        let panicked = Mutex::new_initialized(BindAdmission::default());
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            let _ = run_bind_and_register(
                &panicked,
                begin_admission,
                accept_binding,
                finish_admission,
                |_| panic!("injected bind panic"),
            );
        }));
        assert!(outcome.is_err());
        let state = panicked.lock();
        assert_eq!(state.pending, 0);
        assert!(state.quarantined);
    }

    #[test]
    fn expired_weak_view_is_not_pruned_before_address_teardown() {
        let state = Arc::new(AtomicU8::new(REG_LIVE));
        let mut registry = Vec::new();
        registry.push(Registration {
            view: Weak::new(),
            state: state.clone(),
            gate: test_quarantine_handle(&Arc::new(dma_api::DmaMemoryAccess::default())),
        });
        let mut snapshot = Vec::new();

        // The last strong reference is gone, but its destructor has not yet
        // confirmed that it removed the device address.
        assert!(matches!(
            snapshot_registrations(&mut registry, &mut snapshot),
            Err(Error::Busy)
        ));
        assert_eq!(registry.len(), 1);

        state.store(REG_RELEASED, Ordering::Release);
        assert!(snapshot_registrations(&mut registry, &mut snapshot).is_ok());
        assert!(registry.is_empty());
        assert!(snapshot.is_empty());
    }

    #[test]
    fn quarantined_registration_and_domain_fault_reject_snapshot() {
        let live_state = Arc::new(AtomicU8::new(REG_LIVE));
        let released_state = Arc::new(AtomicU8::new(REG_RELEASED));
        let live_gate = Arc::new(dma_api::DmaMemoryAccess::default());
        let released_gate = Arc::new(dma_api::DmaMemoryAccess::default());
        let mut registry = Vec::new();
        registry.push(Registration {
            view: Weak::new(),
            state: live_state.clone(),
            gate: test_quarantine_handle(&live_gate),
        });
        registry.push(Registration {
            view: Weak::new(),
            state: released_state.clone(),
            gate: test_quarantine_handle(&released_gate),
        });
        let mut snapshot = Vec::new();

        quarantine_registrations(&registry);
        assert_eq!(live_state.load(Ordering::Acquire), REG_QUARANTINED);
        assert_eq!(released_state.load(Ordering::Acquire), REG_RELEASED);
        assert!(live_gate.is_quarantined());
        assert!(matches!(
            live_gate.try_cpu_access(),
            Err(DmaAccessError::Quarantined)
        ));
        assert!(!released_gate.is_quarantined());
        assert!(released_gate.try_cpu_access().is_ok());

        // Repeated quarantine calls must remain idempotent and never touch released gates.
        quarantine_registrations(&registry);
        assert_eq!(live_state.load(Ordering::Acquire), REG_QUARANTINED);
        assert_eq!(released_state.load(Ordering::Acquire), REG_RELEASED);
        assert!(live_gate.is_quarantined());
        assert!(released_gate.try_cpu_access().is_ok());

        assert!(matches!(
            snapshot_registrations(&mut registry, &mut snapshot),
            Err(Error::Quarantined)
        ));
        assert_eq!(registry.len(), 1);
        assert!(released_gate.try_cpu_access().is_ok());
    }

    #[test]
    fn live_snapshot_reuses_storage_and_observes_registry_changes() {
        let registry = Arc::new(Mutex::new_initialized(Vec::new()));
        let drops = Arc::new(AtomicUsize::new(0));
        let first = test_registration(&registry, &drops);
        let second = test_registration(&registry, &drops);
        let mut snapshot = Vec::new();
        snapshot_registrations(&mut registry.lock(), &mut snapshot).unwrap();
        assert_eq!(snapshot.len(), 2);
        assert!(Arc::ptr_eq(&snapshot[0], &first));
        assert!(Arc::ptr_eq(&snapshot[1], &second));
        let capacity = snapshot.capacity();
        let storage = snapshot.as_ptr();

        // Warm snapshots reuse their allocation, but never cache the live set.
        for _ in 0..4 {
            snapshot.clear();
            snapshot_registrations(&mut registry.lock(), &mut snapshot).unwrap();
            assert_eq!(snapshot.len(), 2);
            assert_eq!(snapshot.capacity(), capacity);
            assert_eq!(snapshot.as_ptr(), storage);
        }
        drop(first);
        drop(second);
        assert_eq!(drops.load(Ordering::Acquire), 0);
        snapshot.clear(); // Last references must be released without the lock.
        assert_eq!(drops.load(Ordering::Acquire), 2);
        let third = test_registration(&registry, &drops);
        snapshot_registrations(&mut registry.lock(), &mut snapshot).unwrap();
        assert_eq!(registry.lock().len(), 1);
        assert_eq!(snapshot.len(), 1);
        assert!(Arc::ptr_eq(&snapshot[0], &third));
        assert_eq!(snapshot.capacity(), capacity);
        assert_eq!(snapshot.as_ptr(), storage);
        drop(third);
        snapshot.clear();
        assert_eq!(drops.load(Ordering::Acquire), 3);
        snapshot_registrations(&mut registry.lock(), &mut snapshot).unwrap();
        assert!(registry.lock().is_empty());
        assert!(snapshot.is_empty());
    }

    #[test]
    fn failed_snapshot_retains_partial_views_and_quarantine_precedes_busy() {
        let registry = Arc::new(Mutex::new_initialized(Vec::new()));
        let drops = Arc::new(AtomicUsize::new(0));
        let live = test_registration(&registry, &drops);
        let pending_state = Arc::new(AtomicU8::new(REG_LIVE));
        let gate = Arc::new(dma_api::DmaMemoryAccess::default());
        registry.lock().push(Registration {
            view: Weak::new(),
            state: pending_state.clone(),
            gate: test_quarantine_handle(&gate),
        });
        let mut snapshot = Vec::new();
        assert!(matches!(
            snapshot_registrations(&mut registry.lock(), &mut snapshot),
            Err(Error::Busy)
        ));
        assert_eq!(snapshot.len(), 1);
        assert!(Arc::ptr_eq(&snapshot[0], &live));
        drop(live);
        assert_eq!(drops.load(Ordering::Acquire), 0);
        snapshot.clear();
        assert_eq!(drops.load(Ordering::Acquire), 1);

        // Even an earlier teardown in progress must not hide later isolation.
        let quarantined = test_registration(&registry, &drops);
        quarantined.mapping().quarantine_handle().quarantine();
        assert!(matches!(
            snapshot_registrations(&mut registry.lock(), &mut snapshot),
            Err(Error::Quarantined)
        ));
        assert!(snapshot.is_empty());
        assert_eq!(registry.lock().len(), 2);
        pending_state.store(REG_RELEASED, Ordering::Release);
        drop(quarantined);
        assert_eq!(drops.load(Ordering::Acquire), 2);
    }

    #[test]
    fn publish_failure_preserves_dma_access_error_without_launching() {
        let dma = test_device();
        let mut pool = DmaAccessPool::new_with_limits(
            dma.clone(),
            MAX_REGISTRATIONS,
            MAX_REGISTRATIONS,
            NonZeroUsize::MIN,
        )
        .unwrap();
        let gate = Arc::new(dma_api::DmaMemoryAccess::default());
        let stats = Arc::new(SessionStats::default());
        let view = test_registered_view(&dma, &gate, &stats);
        let quarantine = view.mapping().quarantine_handle();
        let mut snapshot = alloc::vec![view];
        let mut inflight = None;

        let prepared = pool
            .prepare_batch_iter(snapshot.iter().map(|v| (v.mapping(), RAW_ACCESS)))
            .unwrap();
        let (result, publish_error) = run_publish_submit(
            prepared,
            &mut inflight,
            &mut snapshot,
            &stats,
            |before_publish| {
                quarantine.quarantine();
                before_publish()
            },
        );
        assert_eq!(result, Err(RknpuError::DmaError));
        assert!(matches!(publish_error, Some(DmaAccessError::Quarantined)));
        assert!(matches!(
            access_error(publish_error.unwrap()),
            Error::Quarantined
        ));
        assert!(inflight.is_none());
        assert_eq!(snapshot.len(), 1);
        assert_eq!(stats.submissions.load(Ordering::Relaxed), 0);
        assert_eq!(pool.stats().published_batches, 0);
        assert_eq!(pool.stats().cancelled_batches, 1);
        drop(snapshot);

        let clean_gate = Arc::new(dma_api::DmaMemoryAccess::default());
        let clean_view = test_registered_view(&dma, &clean_gate, &stats);
        let mut clean_snapshot = alloc::vec![clean_view];
        let prepared = pool
            .prepare_batch_iter(clean_snapshot.iter().map(|v| (v.mapping(), RAW_ACCESS)))
            .unwrap();
        let (result, publish_error) = run_publish_submit(
            prepared,
            &mut inflight,
            &mut clean_snapshot,
            &stats,
            |before_publish| {
                before_publish()?;
                before_publish()
            },
        );
        assert_eq!(result, Err(RknpuError::DmaError));
        assert!(matches!(
            publish_error,
            Some(DmaAccessError::InvalidArgument(_))
        ));
        assert!(matches!(
            access_error(publish_error.unwrap()),
            Error::Dma(DmaAccessError::InvalidArgument(_))
        ));
        let batch = inflight.take().unwrap().batch.take().unwrap();
        // SAFETY: this model batch was never submitted to hardware.
        unsafe { pool.retire_batch_after_stop(batch) }.unwrap();

        assert!(matches!(access_error(DmaAccessError::Busy), Error::Busy));
        assert!(matches!(
            access_error(DmaAccessError::Dma(DmaError::NoMemory)),
            Error::NoMemory
        ));
        assert!(matches!(
            access_error(DmaAccessError::WrongOwner),
            Error::Dma(DmaAccessError::WrongOwner)
        ));
        assert!(matches!(
            access_error(DmaAccessError::Closed),
            Error::Dma(DmaAccessError::Closed)
        ));
        assert!(matches!(
            access_error(DmaAccessError::Full),
            Error::Dma(DmaAccessError::Full)
        ));
    }

    fn test_registration(
        registry: &Arc<Mutex<Vec<Registration>>>,
        drops: &Arc<AtomicUsize>,
    ) -> Arc<RegisteredBuffer> {
        let gate = Arc::new(dma_api::DmaMemoryAccess::default());
        let weak_registry = Arc::downgrade(registry);
        let drops = drops.clone();
        let mapping = test_mapping_with_drop(&gate, move || {
            let registry = weak_registry.upgrade().unwrap();
            assert!(registry.try_lock().is_some(), "teardown must run unlocked");
            drops.fetch_add(1, Ordering::AcqRel);
        });
        let state = Arc::new(AtomicU8::new(REG_LIVE));
        let quarantine = mapping.quarantine_handle();
        let stats = Arc::new(SessionStats::default());
        stats.register();
        let view = Arc::new(RegisteredBuffer {
            mapping: Some(mapping),
            segment: DmaSegment::new(DmaAddr::from(0x2000), NonZeroUsize::new(4096).unwrap()),
            state: state.clone(),
            stats,
        });
        registry.lock().push(Registration {
            view: Arc::downgrade(&view),
            state,
            gate: quarantine,
        });
        view
    }

    fn begin_admission(state: &mut BindAdmission) -> Result<DeviceDma, Error> {
        state.begin()?;
        Ok(test_device())
    }

    fn accept_binding(
        state: &mut BindAdmission,
        mapping: &mut Option<DmaMapping>,
        _snapshot: &mut Vec<Arc<RegisteredBuffer>>,
    ) -> Result<Option<DmaMapping>, Error> {
        assert!(matches!(state.check_submit(), Err(Error::Busy)));
        Ok(mapping.take())
    }

    fn reuse_binding(
        _state: &mut BindAdmission,
        _mapping: &mut Option<DmaMapping>,
        _snapshot: &mut Vec<Arc<RegisteredBuffer>>,
    ) -> Result<Option<DmaMapping>, Error> {
        Ok(None)
    }

    fn reject_binding(
        _state: &mut BindAdmission,
        _mapping: &mut Option<DmaMapping>,
        _snapshot: &mut Vec<Arc<RegisteredBuffer>>,
    ) -> Result<Option<DmaMapping>, Error> {
        Err(Error::NoMemory)
    }

    fn finish_admission(state: &mut BindAdmission, quarantine_reason: Option<&str>) {
        state.finish(quarantine_reason.is_some());
    }

    fn test_quarantine_handle(gate: &Arc<dma_api::DmaMemoryAccess>) -> BackingQuarantine {
        test_mapping(gate).quarantine_handle()
    }

    fn test_mapping(gate: &Arc<dma_api::DmaMemoryAccess>) -> DmaMapping {
        test_mapping_with_drop(gate, || {})
    }

    fn test_mapping_with_drop(
        gate: &Arc<dma_api::DmaMemoryAccess>,
        on_drop: impl FnOnce() + Send + Sync + 'static,
    ) -> DmaMapping {
        let device = test_device();
        test_mapping_for_device(&device, gate, on_drop)
    }

    fn test_registered_view(
        device: &DeviceDma,
        gate: &Arc<dma_api::DmaMemoryAccess>,
        stats: &Arc<SessionStats>,
    ) -> Arc<RegisteredBuffer> {
        let mapping = test_mapping_for_device(device, gate, || {});
        stats.register();
        Arc::new(RegisteredBuffer {
            mapping: Some(mapping),
            segment: DmaSegment::new(DmaAddr::from(0x2000), NonZeroUsize::new(4096).unwrap()),
            state: Arc::new(AtomicU8::new(REG_LIVE)),
            stats: stats.clone(),
        })
    }

    fn test_mapping_for_device(
        device: &DeviceDma,
        gate: &Arc<dma_api::DmaMemoryAccess>,
        on_drop: impl FnOnce() + Send + Sync + 'static,
    ) -> DmaMapping {
        use dma_api::{CpuAccessModel, CpuMemoryType, DmaMappingBacking};
        struct Backing {
            device: DeviceDma,
            gate: Arc<dma_api::DmaMemoryAccess>,
            segments: [DmaSegment; 1],
            on_drop: Option<Box<dyn FnOnce() + Send + Sync>>,
        }
        impl Drop for Backing {
            fn drop(&mut self) {
                if let Some(on_drop) = self.on_drop.take() {
                    on_drop();
                }
            }
        }
        // SAFETY: host test model never touches hardware.
        unsafe impl DmaMappingBacking for Backing {
            fn device(&self) -> &DeviceDma {
                &self.device
            }
            fn segments(&self) -> &[DmaSegment] {
                &self.segments
            }
            fn direction(&self) -> DmaDirection {
                RAW_ACCESS
            }
            fn cpu_memory_type(&self) -> CpuMemoryType {
                CpuMemoryType::WriteBack
            }
            fn access_model(&self) -> CpuAccessModel {
                CpuAccessModel::SharedBytes
            }
            fn access_gate(&self) -> &Arc<dma_api::DmaMemoryAccess> {
                &self.gate
            }
            unsafe fn sync_for_device(&self, _: DmaDirection) {}
            unsafe fn sync_for_cpu(&self, _: DmaDirection) {}
        }
        let backing = Box::new(Backing {
            device: device.clone(),
            gate: gate.clone(),
            segments: [DmaSegment::new(
                DmaAddr::from(0x2000),
                NonZeroUsize::new(4096).unwrap(),
            )],
            on_drop: Some(Box::new(on_drop)),
        });
        // SAFETY: host test model never touches hardware.
        unsafe { DmaMapping::from_backing(device, backing) }.unwrap()
    }

    fn test_device() -> DeviceDma {
        use core::num::NonZeroU64;

        use dma_api::{
            DmaAllocation, DmaBinding, DmaCache, DmaCoherency, DmaConstraints, DmaDeviceInfo,
            DmaDomainId, DmaStreaming,
        };
        struct DummyOp;
        unsafe impl DmaAllocation for DummyOp {
            fn page_size(&self) -> usize {
                4096
            }
            unsafe fn alloc_contiguous(
                &self,
                _: DmaConstraints,
                _: core::alloc::Layout,
            ) -> Result<dma_api::DmaAllocHandle, DmaError> {
                Err(DmaError::NoMemory)
            }
            unsafe fn dealloc_contiguous(
                &self,
                _: dma_api::DmaAllocHandle,
            ) -> Result<(), DmaError> {
                Ok(())
            }
            unsafe fn alloc_coherent(
                &self,
                _: DmaConstraints,
                _: core::alloc::Layout,
            ) -> Result<dma_api::DmaAllocHandle, DmaError> {
                Err(DmaError::NoMemory)
            }
            unsafe fn dealloc_coherent(&self, _: dma_api::DmaAllocHandle) -> Result<(), DmaError> {
                Err(DmaError::CoherentReleaseFailed)
            }
        }
        unsafe impl DmaStreaming for DummyOp {
            unsafe fn map_streaming(
                &self,
                _: DmaConstraints,
                _: core::ptr::NonNull<u8>,
                _: NonZeroUsize,
                _: DmaDirection,
            ) -> Result<dma_api::DmaMapHandle, DmaError> {
                Err(DmaError::MappingFailed)
            }
            unsafe fn unmap_streaming(&self, _: dma_api::DmaMapHandle) -> Result<(), DmaError> {
                Ok(())
            }
        }
        impl DmaBinding for DummyOp {
            fn domain_id(&self) -> DmaDomainId {
                DmaDomainId::Translated(NonZeroU64::new(1).unwrap())
            }
        }
        impl DmaCache for DummyOp {}
        let info = DmaDeviceInfo::new(
            DmaDomainId::Translated(NonZeroU64::new(1).unwrap()),
            DmaCoherency::Coherent,
            DmaConstraints::new(u32::MAX as u64),
        );
        DeviceDma::new_shared(info, Arc::new(DummyOp)).unwrap()
    }
}
