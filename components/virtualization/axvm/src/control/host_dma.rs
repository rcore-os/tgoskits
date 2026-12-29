//! Physical DMA policy for a control-owner operation.

use std::{sync::Arc, vec::Vec};

use axdevice::{DeviceLifecycle, HostDmaCapability};

use super::Owner;
use crate::{
    AxVmError, AxVmResult,
    guest_memory::{BoundHostMappingOwner, CommittedMappings},
    vm::HostDmaBlocker,
};

#[derive(Default)]
pub(super) struct HostDmaOwners {
    unknown: Option<HostDmaBlocker>,
    managed: Vec<ManagedOwner>,
}

struct ManagedOwner {
    lifecycle: Arc<dyn DeviceLifecycle>,
    name: String,
    window: HostDmaBlocker,
}

impl HostDmaOwners {
    fn with_snapshots(committed: &CommittedMappings, pending: Option<&CommittedMappings>) -> Self {
        let mut owners = Self::default();
        for mappings in std::iter::once(committed).chain(pending) {
            for (window, assignments) in mappings.active_host_windows() {
                owners.include_window(window, assignments);
            }
        }
        owners
    }

    fn include_window(&mut self, window: HostDmaBlocker, owners: &[BoundHostMappingOwner]) {
        if owners.is_empty() {
            self.unknown.get_or_insert(window);
        }
        for owner in owners {
            match owner.dma() {
                HostDmaCapability::NoGuestDma => {}
                HostDmaCapability::Unmanaged => {
                    self.unknown.get_or_insert(window);
                }
                HostDmaCapability::Managed(lifecycle) => {
                    if !self
                        .managed
                        .iter()
                        .any(|entry| Arc::ptr_eq(&entry.lifecycle, lifecycle))
                    {
                        self.managed.push(ManagedOwner {
                            lifecycle: lifecycle.clone(),
                            name: owner.name().into(),
                            window,
                        });
                    }
                }
            }
        }
    }

    pub(super) const fn unknown_blocker(&self) -> Option<HostDmaBlocker> {
        self.unknown
    }

    pub(super) fn revoke_blocker(&self) -> Option<HostDmaBlocker> {
        // A suspended owner could resume with physical addresses programmed
        // before the update. Without range-specific DMA isolation, live RAM
        // revocation cannot be followed by a safe resume.
        self.unknown
            .or_else(|| self.managed.first().map(|entry| entry.window))
    }

    /// Suspend and resume only from control-owner task context, without locks.
    /// Compensate the attempted transition, including an owner that may have
    /// failed after changing its state.
    pub(super) fn suspend(&self) -> Result<(), Box<(AxVmError, Option<AxVmError>)>> {
        transition(&self.managed, true)
    }

    pub(super) fn resume(&self) -> Result<(), Box<(AxVmError, Option<AxVmError>)>> {
        transition(&self.managed, false)
    }

    /// Called after vCPU exit, so a later guest store cannot rearm DMA.
    ///
    /// An owner whose terminal stop already succeeded is recorded in
    /// `confirmed`. A later teardown retry must not stop a terminally stopped
    /// owner again, while a failed owner stays unconfirmed so the next retry
    /// surfaces its error again instead of masking it.
    pub(super) fn stop(
        &self,
        confirmed: &mut Vec<Arc<dyn DeviceLifecycle>>,
    ) -> Result<(), Box<(HostDmaBlocker, AxVmError)>> {
        let mut first_error = None;
        for owner in self.managed.iter().rev() {
            if confirmed
                .iter()
                .any(|stopped| Arc::ptr_eq(stopped, &owner.lifecycle))
            {
                continue;
            }
            match owner.lifecycle.stop() {
                Ok(()) => confirmed.push(owner.lifecycle.clone()),
                Err(error) => {
                    warn!("host assignment {} ({}): {error}", owner.name, owner.window);
                    first_error.get_or_insert_with(|| {
                        (
                            owner.window,
                            AxVmError::device("stop host assignment", error),
                        )
                    });
                }
            }
        }
        first_error.map_or(Ok(()), |failure| Err(Box::new(failure)))
    }
}

fn transition(
    owners: &[ManagedOwner],
    suspending: bool,
) -> Result<(), Box<(AxVmError, Option<AxVmError>)>> {
    let (operation, opposite) = if suspending {
        ("suspend host assignment", "undo host assignment suspend")
    } else {
        ("resume host assignment", "undo host assignment resume")
    };
    let ordered = |i| &owners[if suspending { owners.len() - 1 - i } else { i }];
    let operate = |owner: &ManagedOwner, suspend| {
        if suspend {
            owner.lifecycle.suspend()
        } else {
            owner.lifecycle.resume()
        }
    };
    for index in 0..owners.len() {
        let owner = ordered(index);
        if let Err(error) = operate(owner, suspending) {
            warn!(
                "{operation}: host assignment {} ({}): {error}",
                owner.name, owner.window
            );
            let mut rollback = None;
            for index in (0..=index).rev() {
                if let Err(error) = operate(ordered(index), !suspending) {
                    rollback.get_or_insert_with(|| AxVmError::device(opposite, error));
                }
            }
            return Err(Box::new((AxVmError::device(operation, error), rollback)));
        }
    }
    Ok(())
}

impl Owner {
    pub(super) fn require_known_host_dma(&self, operation: &'static str) -> AxVmResult {
        if let Some(blocker) = self.exposed_host_dma().unknown_blocker() {
            return Err(blocker.into_error(operation));
        }
        Ok(())
    }

    pub(super) fn exposed_host_dma(&self) -> HostDmaOwners {
        if self
            .run
            .as_ref()
            .is_some_and(|run| self.last_run == Some(run.id))
        {
            self.prepared_host_dma()
        } else {
            HostDmaOwners::default()
        }
    }

    pub(super) fn prepared_host_dma(&self) -> HostDmaOwners {
        let Some(run) = &self.run else {
            return HostDmaOwners::default();
        };
        let mut owners = HostDmaOwners::with_snapshots(
            &run.committed,
            // Activation may have reached only some vCPU owners.
            run.pending_memory
                .as_ref()
                .map(|pending| pending.staged.owner()),
        );
        if owners.unknown.is_none() {
            owners.unknown = match &self.vm.resources.host_access {
                Some(access) => access.port_blocker(),
                None => Some(HostDmaBlocker::UnpreparedAddressSpace),
            };
        }
        owners
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    use axdevice::{
        DeviceGraphBuilder, DeviceManagerError, DeviceManagerResult, DeviceNodeId, DeviceNodeSpec,
        DeviceRequirements, HostDmaBinding, HostDmaEvidence, HostMappingOwner,
        HostPassthroughMapping, ResourcePools,
    };

    use super::*;
    use crate::{RunId, VmKey, guest_memory::MemoryRevision, layout::build_address_layout};

    struct PhysicalStop {
        expected_success: bool,
        calls: AtomicUsize,
    }

    struct PhysicalStopBinder {
        expected_success: bool,
        binds: AtomicUsize,
        owners: Mutex<Vec<Arc<PhysicalStop>>>,
    }

    impl PhysicalStopBinder {
        fn new(expected_success: bool) -> Arc<Self> {
            Arc::new(Self {
                expected_success,
                binds: AtomicUsize::new(0),
                owners: Mutex::new(Vec::new()),
            })
        }

        fn bound_owner(&self) -> Arc<PhysicalStop> {
            self.owners.lock().unwrap()[0].clone()
        }
    }

    // SAFETY: each bind returns a new controlled stop result that owns
    // neither a host mapping nor physical DMA; this unit test prepares one run.
    unsafe impl HostDmaBinding for PhysicalStopBinder {
        fn bind(&self) -> HostDmaCapability {
            self.binds.fetch_add(1, Ordering::AcqRel);
            let owner = Arc::new(PhysicalStop {
                expected_success: self.expected_success,
                calls: AtomicUsize::new(0),
            });
            self.owners.lock().unwrap().push(owner.clone());
            HostDmaCapability::Managed(owner)
        }
    }

    impl DeviceLifecycle for PhysicalStop {
        fn reset(&self) -> DeviceManagerResult {
            unreachable!("a stopped run must not reset and reuse its owner")
        }

        fn suspend(&self) -> DeviceManagerResult {
            unreachable!("suspend is not a terminal stop proof")
        }

        fn resume(&self) -> DeviceManagerResult {
            unreachable!("retirement must never resume DMA")
        }

        fn stop(&self) -> DeviceManagerResult {
            self.calls.fetch_add(1, Ordering::Relaxed);
            if self.expected_success {
                Ok(())
            } else {
                Err(DeviceManagerError::InvalidState {
                    operation: "test physical stop",
                    detail: "DMA still active".into(),
                })
            }
        }
    }

    fn snapshot(assignments: &[(u64, HostDmaEvidence)], active: bool) -> CommittedMappings {
        let mut builder = DeviceGraphBuilder::new();
        for (index, (base, capability)) in assignments.iter().enumerate() {
            // Adjacent sub-page declarations round into a shared leaf;
            // another window may refer to the same managed owner.
            let mapping = HostPassthroughMapping::new(*base, *base, 0x80).unwrap();
            let name = format!("owner-{index}");
            // SAFETY: this test only constructs descriptors and invokes
            // simulated callbacks; it never maps hardware or starts DMA.
            let node = unsafe {
                let owner = HostMappingOwner::unmanaged(name.clone(), mapping)
                    .with_dma_evidence(capability.clone());
                DeviceNodeSpec::host_passthrough(
                    DeviceNodeId::new(name).unwrap(),
                    DeviceRequirements::new(),
                )
                .with_host_mapping(mapping, vec![owner])
            };
            builder.add(node).unwrap();
        }
        let graph = builder
            .declare()
            .unwrap()
            .resolve(ResourcePools::new())
            .unwrap();
        let layout = build_address_layout(0, 0x10000, graph.host_mappings(), &[], &[]).unwrap();
        let revision = MemoryRevision {
            run: RunId::new(VmKey::new(0, 1), 1),
            sequence: 1,
        };
        CommittedMappings::from_leases(revision, &[])
            .unwrap()
            .with_device_windows(&[], layout.mappings(), Some(&graph), active, None)
    }

    #[test]
    fn cpu_window_does_not_mask_unknown_in_a_page_rounded_pending_root() {
        let cpu = (0x1080, HostDmaEvidence::NoGuestDma);
        let committed = snapshot(core::slice::from_ref(&cpu), true);
        let mut pending = snapshot(&[cpu, (0x1100, HostDmaEvidence::Unmanaged)], false);
        assert!(
            HostDmaOwners::with_snapshots(&committed, Some(&pending))
                .revoke_blocker()
                .is_none()
        );
        pending.activate_host_windows();
        let risk = HostDmaOwners::with_snapshots(&committed, Some(&pending));
        assert_eq!(
            risk.unknown_blocker(),
            Some(HostDmaBlocker::HostMapping {
                guest_base: 0x1000.into(),
                host_base: 0x1000.into(),
                length: 0x1000,
            })
        );
    }

    #[test]
    fn managed_owner_must_confirm_terminal_stop_once_across_windows_and_roots() {
        for expected_success in [true, false] {
            let binder = PhysicalStopBinder::new(expected_success);
            let committed = snapshot(
                &[
                    (0x1000, HostDmaEvidence::Managed(binder.clone())),
                    (0x3000, HostDmaEvidence::Managed(binder.clone())),
                ],
                true,
            );
            assert_eq!(binder.binds.load(Ordering::Acquire), 1);
            let owner = binder.bound_owner();
            let pending = committed.with_revision(MemoryRevision {
                sequence: 2,
                ..committed.revision()
            });
            let risk = HostDmaOwners::with_snapshots(&committed, Some(&pending));
            assert!(risk.unknown_blocker().is_none());
            assert!(
                risk.revoke_blocker().is_some(),
                "live revocation cannot reuse a terminal owner"
            );
            let mut confirmed = Vec::new();
            assert_eq!(risk.stop(&mut confirmed).is_ok(), expected_success);
            assert_eq!(owner.calls.load(Ordering::Relaxed), 1);
            let expected_confirmed = if expected_success { 1 } else { 0 };
            assert_eq!(confirmed.len(), expected_confirmed);
            // A confirmed owner is terminal and is not stopped again, while a
            // failed owner stays unconfirmed and reports its error on retry.
            let mut retry = confirmed.clone();
            assert_eq!(risk.stop(&mut retry).is_ok(), expected_success);
            assert_eq!(
                owner.calls.load(Ordering::Relaxed),
                if expected_success { 1 } else { 2 }
            );
            assert_eq!(retry.len(), expected_confirmed);
        }
    }
}
