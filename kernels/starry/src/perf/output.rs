//! Owned perf ring destination shared by task and IRQ producers.

use alloc::sync::{Arc, Weak};
use core::{
    any::Any,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

struct PerfRingState {
    ring_vaddr: usize,
    ring_len: usize,
    anchor: Arc<dyn Any + Send + Sync>,
    writer_active: AtomicBool,
    lost_records: AtomicU64,
}

/// Kernel mapping geometry, lifetime, and producer serialization as one value.
#[derive(Clone)]
pub(crate) struct PerfRingOutput {
    state: Arc<PerfRingState>,
}

/// Non-owning reference retained by an event while the VMA or a redirect owns
/// the actual ring output.
#[derive(Clone)]
pub(crate) struct PerfRingWeak {
    state: Weak<PerfRingState>,
}

/// Context that owns a perf event's output.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PerfOutputScope {
    /// Generation-bearing scheduler thread identity encoded as `u64`.
    Task(u64),
    /// Logical CPU id for a system-wide event.
    Cpu(usize),
}

/// Invalid `PERF_EVENT_IOC_SET_OUTPUT` relationship.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PerfOutputRedirectError {
    /// An event cannot redirect output to itself.
    SameEvent,
    /// Source and target do not share one task or CPU perf context.
    DifferentScope,
}

/// Own-ring and redirect state with one coherent selection point.
pub(crate) struct PerfOutputRoute {
    owned: Option<PerfRingWeak>,
    redirect: Option<PerfRingOutput>,
}

impl core::fmt::Debug for PerfOutputRoute {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PerfOutputRoute")
            .field("has_own_ring", &self.owned().is_some())
            .field("redirected", &self.redirect.is_some())
            .finish()
    }
}

/// Exclusive, bounded producer lease for one perf ring.
pub(crate) struct PerfRingWriteGuard<'a> {
    state: &'a PerfRingState,
}

impl Drop for PerfRingWriteGuard<'_> {
    fn drop(&mut self) {
        self.state.writer_active.store(false, Ordering::Release);
    }
}

impl PerfRingOutput {
    /// Builds an output snapshot from live ring geometry.
    pub(crate) fn new(
        ring_vaddr: usize,
        ring_len: usize,
        anchor: Arc<dyn Any + Send + Sync>,
    ) -> Self {
        Self {
            state: Arc::new(PerfRingState {
                ring_vaddr,
                ring_len,
                anchor,
                writer_active: AtomicBool::new(false),
                lost_records: AtomicU64::new(0),
            }),
        }
    }

    /// Borrows the same backing owner for original and redirected writes.
    pub(crate) fn backing(&self) -> &(dyn Any + Send + Sync) {
        self.state.anchor.as_ref()
    }

    /// Returns the kernel virtual address of the perf header page.
    pub(crate) fn ring_vaddr(&self) -> usize {
        self.state.ring_vaddr
    }

    /// Returns the complete mapping length, including the header page.
    pub(crate) fn ring_len(&self) -> usize {
        self.state.ring_len
    }

    /// Returns a non-owning event-side reference to this ring.
    pub(crate) fn downgrade(&self) -> PerfRingWeak {
        PerfRingWeak {
            state: Arc::downgrade(&self.state),
        }
    }

    /// Builds the opaque VMA retainer for this ring.
    ///
    /// Retaining the complete output keeps both the backing pages and the
    /// shared producer gate live for exactly as long as the mapping or a
    /// redirected event can publish records.
    pub(crate) fn mapping_anchor(&self) -> Arc<dyn Any + Send + Sync> {
        Arc::new(self.clone())
    }

    /// Tries to reserve the ring for one kernel producer.
    ///
    /// Hard-IRQ producers never wait: one failed CAS drops the record. Process
    /// producers use the same gate, so a redirected or inherited output cannot
    /// race an overflow running on another CPU.
    pub(crate) fn try_begin_write(&self) -> Option<PerfRingWriteGuard<'_>> {
        self.state
            .writer_active
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| PerfRingWriteGuard { state: &self.state })
    }

    /// Accounts one record dropped because another producer owns the ring.
    pub(crate) fn record_contention_drop(&self) {
        self.state.lost_records.fetch_add(1, Ordering::Relaxed);
    }

    /// Returns the number of records dropped at the bounded writer gate.
    #[cfg(all(test, not(axtest)))]
    pub(crate) fn contention_drops(&self) -> u64 {
        self.state.lost_records.load(Ordering::Relaxed)
    }
}

impl PerfRingWeak {
    /// Upgrades while either the user VMA or a redirect still owns the ring.
    pub(crate) fn upgrade(&self) -> Option<PerfRingOutput> {
        self.state.upgrade().map(|state| PerfRingOutput { state })
    }
}

impl PerfOutputRoute {
    /// Creates an event with no mmap ring and no redirect.
    pub(crate) const fn new() -> Self {
        Self {
            owned: None,
            redirect: None,
        }
    }

    /// Publishes the event's own mmap ring without retaining the VMA.
    pub(crate) fn publish_owned(&mut self, output: &PerfRingOutput) {
        self.owned = Some(output.downgrade());
    }

    /// Returns the event's own ring while a VMA or redirect still pins it.
    pub(crate) fn owned(&self) -> Option<PerfRingOutput> {
        self.owned.as_ref()?.upgrade()
    }

    /// Returns the effective output and whether it is redirected.
    pub(crate) fn effective(&self) -> Option<(PerfRingOutput, bool)> {
        self.redirect
            .clone()
            .map(|output| (output, true))
            .or_else(|| self.owned().map(|output| (output, false)))
    }

    /// Returns the currently selected output for use as another event's
    /// redirect target. This follows an existing redirect, matching Linux's
    /// output-chain semantics.
    pub(crate) fn effective_output(&self) -> Option<PerfRingOutput> {
        self.effective().map(|(output, _)| output)
    }

    /// Replaces the redirect target and returns the previous owner for retirement.
    pub(crate) fn replace_redirect(
        &mut self,
        output: Option<PerfRingOutput>,
    ) -> Option<PerfRingOutput> {
        core::mem::replace(&mut self.redirect, output)
    }

    /// Atomically replaces the redirect target.
    pub(crate) fn redirect(&mut self, output: PerfRingOutput) {
        drop(self.replace_redirect(Some(output)));
    }

    /// Detaches a redirect so future writes use the event's own ring.
    pub(crate) fn detach(&mut self) {
        drop(self.replace_redirect(None));
    }

    /// Withdraws every output during final teardown.
    pub(crate) fn clear(&mut self) {
        self.redirect = None;
        self.owned = None;
    }
}

/// Validates the Linux same-context output relationship.
pub(crate) const fn validate_output_redirect(
    source_id: u64,
    target_id: u64,
    source_scope: PerfOutputScope,
    target_scope: PerfOutputScope,
) -> Result<(), PerfOutputRedirectError> {
    if source_id == target_id {
        return Err(PerfOutputRedirectError::SameEvent);
    }
    let same_scope = match (source_scope, target_scope) {
        (PerfOutputScope::Task(source), PerfOutputScope::Task(target)) => source == target,
        (PerfOutputScope::Cpu(source), PerfOutputScope::Cpu(target)) => source == target,
        _ => false,
    };
    if !same_scope {
        return Err(PerfOutputRedirectError::DifferentScope);
    }
    Ok(())
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::*;

    struct DropProbe(Arc<AtomicBool>);

    impl Drop for DropProbe {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    #[test]
    fn output_snapshot_pins_ring_until_the_writer_finishes() {
        let dropped = Arc::new(AtomicBool::new(false));
        let owner = Arc::new(DropProbe(Arc::clone(&dropped)));
        let anchor: Arc<dyn Any + Send + Sync> = owner.clone();
        let output = PerfRingOutput::new(0x1000, 0x2000, anchor);

        drop(owner);
        assert!(
            !dropped.load(Ordering::Acquire),
            "an output snapshot must retain the ring after fd/task teardown"
        );
        assert_eq!(output.ring_vaddr(), 0x1000);
        assert_eq!(output.ring_len(), 0x2000);

        let mapping_anchor = output.mapping_anchor();
        drop(output);
        assert!(
            !dropped.load(Ordering::Acquire),
            "the VMA anchor must retain the complete output snapshot"
        );
        drop(mapping_anchor);
        assert!(dropped.load(Ordering::Acquire));
    }

    #[test]
    fn cloned_outputs_share_one_bounded_writer_gate() {
        let anchor: Arc<dyn Any + Send + Sync> = Arc::new(());
        let output = PerfRingOutput::new(0x3000, 0x4000, anchor);
        let clone = output.clone();

        let writer = output
            .try_begin_write()
            .expect("the first producer must acquire the output");
        assert!(
            clone.try_begin_write().is_none(),
            "an IRQ producer must drop instead of racing or waiting for another CPU"
        );
        clone.record_contention_drop();
        assert_eq!(clone.contention_drops(), 1);
        drop(writer);
        assert!(
            clone.try_begin_write().is_some(),
            "releasing one snapshot must publish the shared ring to every producer"
        );
    }

    #[test]
    fn detach_restores_the_events_own_ring() {
        let own = PerfRingOutput::new(0x5000, 0x2000, Arc::new(1_u32));
        let redirected = PerfRingOutput::new(0x9000, 0x2000, Arc::new(2_u32));
        let mut route = PerfOutputRoute::new();
        route.publish_owned(&own);
        route.redirect(redirected.clone());

        let (selected, is_redirected) = route.effective().unwrap();
        assert!(is_redirected);
        assert_eq!(selected.ring_vaddr(), redirected.ring_vaddr());
        assert!(core::ptr::eq(selected.backing(), redirected.backing()));

        assert_eq!(
            route.effective_output().unwrap().ring_vaddr(),
            redirected.ring_vaddr()
        );

        route.detach();
        let (selected, is_redirected) = route.effective().unwrap();
        assert!(!is_redirected);
        assert_eq!(selected.ring_vaddr(), own.ring_vaddr());
        assert!(core::ptr::eq(selected.backing(), own.backing()));

        route.clear();
        assert!(route.effective().is_none());
    }

    #[test]
    fn output_redirect_requires_distinct_events_in_one_owner_context() {
        let task = PerfOutputScope::Task(0x1_0000_0007);
        let other_task = PerfOutputScope::Task(0x2_0000_0007);
        let cpu = PerfOutputScope::Cpu(1);

        assert!(validate_output_redirect(10, 11, task, task).is_ok());
        assert!(validate_output_redirect(10, 10, task, task).is_err());
        assert!(validate_output_redirect(10, 11, task, other_task).is_err());
        assert!(validate_output_redirect(10, 11, task, cpu).is_err());
    }
}
