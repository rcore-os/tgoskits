//! vCPU CPU-interface lifecycle binding.

use core::marker::PhantomData;

use super::{
    CpuInterfacePhase, GicV3Native,
    state::{LoadPathFailure, RetirementBatch},
};
use crate::{
    CpuInterfaceSnapshot, CpuInterfaceState, GicVcpuId, HostGicVersion, IntId, InterruptState,
    ListRegisterBacking, ListRegisterState, PhysicalIrqId, PpiId, VgicError, VgicResult,
    backend_result,
};

/// Proof that one platform entry holds its CPU pin and local IRQ mask.
pub struct LocalCpuContext<'cpu> {
    cpu: usize,
    _scope: PhantomData<&'cpu mut &'cpu ()>,
    _not_send: PhantomData<*mut ()>,
}

impl<'cpu> LocalCpuContext<'cpu> {
    /// Creates a scoped capability for the current CPU's interrupt interface.
    ///
    /// # Safety
    ///
    /// The borrowed scope must exclude migration, local IRQ re-entry, and
    /// competing CPU-interface access until the context is dropped. `cpu`
    /// must be the logical ID validated by that scope's CPU pin.
    pub unsafe fn from_pinned_irq_scope<T: ?Sized>(cpu: usize, _scope: &'cpu T) -> Self {
        Self {
            cpu,
            _scope: PhantomData,
            _not_send: PhantomData,
        }
    }

    /// The host logical CPU owning this scope.
    pub const fn cpu(&self) -> usize {
        self.cpu
    }
}

/// Device samples and an optional hardware mapping for one guest entry.
pub struct EntryInputs<'a> {
    /// Private inputs sampled before entering the guest.
    pub ppi_levels: &'a [(PpiId, bool)],
    /// Guest PPI and the already acknowledged host PPI that may back it.
    pub local_ppi: Option<(PpiId, PpiId)>,
}

struct LocalMapping {
    index: usize,
    software: ListRegisterState,
    hardware: ListRegisterState,
}

/// The unique live CPU-interface loan passed to the guest-entry closure.
pub struct LoadedCpuInterface<'entry> {
    binding: &'entry VcpuInterruptBinding,
    mapping: Option<LocalMapping>,
    committed: bool,
    _not_send: PhantomData<*mut ()>,
}

impl LoadedCpuInterface<'_> {
    /// The LR holding the borrowed physical PPI, if any.
    pub fn mapped_list_register(&self) -> Option<usize> {
        self.mapping.as_ref().map(|mapping| mapping.index)
    }
}

impl Drop for LoadedCpuInterface<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.binding.mark_faulted(true);
        }
    }
}

/// Compatibility surface for hosted backend harnesses. Native entry uses the
/// scoped transaction so a loaded hardware loan cannot leave the CPU pin.
#[cfg(any(test, feature = "host-test"))]
#[doc(hidden)]
pub struct LoadedLocalPpi<'binding> {
    binding: &'binding VcpuInterruptBinding,
    mapping: LocalMapping,
}

#[cfg(any(test, feature = "host-test"))]
impl LoadedLocalPpi<'_> {
    /// Returns the LR index for hosted observations.
    pub const fn list_register_index(&self) -> usize {
        self.mapping.index
    }

    /// Saves the hosted mock interface.
    pub fn save(self) -> VgicResult {
        self.save_with_ppi_levels([]).map(|_| ())
    }

    /// Folds sampled inputs while saving the hosted mock interface.
    pub fn save_with_ppi_levels<const N: usize>(
        self,
        levels: [(PpiId, bool); N],
    ) -> VgicResult<[InterruptState; N]> {
        self.binding.save_inner(Some(self.mapping), Some(levels))
    }
}

/// Per-vCPU lifecycle handle returned by `attach_vcpu`.
#[must_use = "dropping the binding detaches the vCPU from its Redistributor"]
pub struct VcpuInterruptBinding {
    controller: GicV3Native,
    vcpu: GicVcpuId,
}

impl core::fmt::Debug for VcpuInterruptBinding {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("VcpuInterruptBinding")
            .field("vcpu", &self.vcpu)
            .field(
                "spi_ownership",
                &self.controller.inner.config.spi_ownership(),
            )
            .finish_non_exhaustive()
    }
}

impl Drop for VcpuInterruptBinding {
    fn drop(&mut self) {
        let vcpus = &self.controller.inner.vcpus;
        if vcpus
            .get(self.vcpu)
            .is_some_and(|state| state.phase != CpuInterfacePhase::Idle)
        {
            return;
        }
        let retired = vcpus.remove(self.vcpu);
        drop(retired);
    }
}

impl VcpuInterruptBinding {
    pub(super) fn new(controller: GicV3Native, vcpu: GicVcpuId) -> Self {
        Self { controller, vcpu }
    }

    /// Returns the attached vCPU.
    pub const fn vcpu(&self) -> GicVcpuId {
        self.vcpu
    }

    /// Loads, lends, then harvests the CPU-local interface as one transaction.
    ///
    /// The closure publishes its exit samples without releasing the pin. A
    /// missing sample still harvests and retires the hardware interface.
    pub fn with_loaded_interface<R, const N: usize>(
        &self,
        _cpu: &LocalCpuContext<'_>,
        inputs: EntryInputs<'_>,
        run: impl FnOnce(&mut LoadedCpuInterface<'_>) -> (R, Option<[(PpiId, bool); N]>),
    ) -> VgicResult<(R, [InterruptState; N])> {
        let mapping = self.load_inner(inputs.local_ppi, inputs.ppi_levels)?;
        let mut loaded = LoadedCpuInterface {
            binding: self,
            mapping,
            committed: false,
            _not_send: PhantomData,
        };
        let (result, levels) = run(&mut loaded);
        let observation = self.save_inner(loaded.mapping.take(), levels);
        loaded.committed = true;
        Ok((result, observation?))
    }

    #[cfg(any(test, feature = "host-test"))]
    #[doc(hidden)]
    pub fn load(&self) -> VgicResult {
        self.load_with_ppi_levels(&[])
    }

    #[cfg(any(test, feature = "host-test"))]
    #[doc(hidden)]
    pub fn load_with_ppi_levels(&self, levels: &[(PpiId, bool)]) -> VgicResult {
        self.load_inner(None, levels).map(drop)
    }

    #[cfg(any(test, feature = "host-test"))]
    #[doc(hidden)]
    pub fn load_with_local_ppi(
        &self,
        mapping: (PpiId, PpiId),
        levels: &[(PpiId, bool)],
    ) -> VgicResult<Option<LoadedLocalPpi<'_>>> {
        Ok(self
            .load_inner(Some(mapping), levels)?
            .map(|mapping| LoadedLocalPpi {
                binding: self,
                mapping,
            }))
    }

    fn mark_faulted(&self, bank_live: bool) {
        if let Ok(mut state) = self
            .controller
            .local_state(self.vcpu, "fault CPU interface")
        {
            state.phase = CpuInterfacePhase::Faulted;
            state.fault_bank_live = bank_live;
        }
    }

    /// Verifies that the current hardware bank has been released.
    pub fn check_unloaded(&self) -> VgicResult {
        let state = self
            .controller
            .local_state(self.vcpu, "release CPU interface bank")?;
        if state.phase == CpuInterfacePhase::Loaded || state.fault_bank_live {
            return Err(VgicError::NativeState {
                operation: "release CPU interface bank",
                vcpu: Some(self.vcpu.raw()),
                intid: None,
                reason: "the hardware bank must still be retired on its CPU",
                kind: crate::StateErrorKind::InvalidState,
                detail: crate::NativeStateDetail::None,
            });
        }
        Ok(())
    }

    /// Checks that no failed guest transaction retains interrupt ownership.
    pub fn check_retired(&self) -> VgicResult {
        let state = self
            .controller
            .local_state(self.vcpu, "retire CPU interface")?;
        if state.phase != CpuInterfacePhase::Idle {
            return Err(VgicError::NativeState {
                operation: "retire CPU interface",
                vcpu: Some(self.vcpu.raw()),
                intid: None,
                reason: "the interface has an outstanding or faulted transaction",
                kind: crate::StateErrorKind::InvalidState,
                detail: crate::NativeStateDetail::None,
            });
        }
        Ok(())
    }

    fn load_inner(
        &self,
        ppi: Option<(PpiId, PpiId)>,
        levels: &[(PpiId, bool)],
    ) -> VgicResult<Option<LocalMapping>> {
        if let Some((guest, _)) = ppi
            && self.controller.inner.backend.capabilities().host_version() != HostGicVersion::V3
        {
            return Err(VgicError::NativeState {
                operation: "load local physical PPI",
                vcpu: Some(self.vcpu.raw()),
                intid: Some(IntId::Ppi(guest)),
                reason: "local PPI mapping requires GICv3",
                kind: crate::StateErrorKind::InvalidState,
                detail: crate::NativeStateDetail::None,
            });
        }
        let load_outcome = self
            .controller
            .delivery(self.vcpu, "load CPU interface")
            .and_then(|mut delivery| delivery.load(levels));
        let mut state = load_outcome.map_err(LoadPathFailure::into_vgic_error)?;
        let mapped = ppi.and_then(|(guest, host)| map_local_ppi(&mut state, guest, host));
        if let Err(error) = backend_result(
            self.controller
                .inner
                .backend
                .load_cpu_interface_snapshot(self.vcpu, &state),
        ) {
            let rollback =
                backend_result(self.controller.inner.backend.reset_cpu_interface(self.vcpu))
                    .and_then(|()| {
                        self.controller
                            .delivery(self.vcpu, "restore failed CPU interface load")
                            .and_then(|mut delivery| {
                                delivery.rollback_load()?;
                                delivery.state.phase = CpuInterfacePhase::Idle;
                                Ok(())
                            })
                            .map_err(LoadPathFailure::into_vgic_error)
                    });
            if let Err(rollback) = rollback {
                self.mark_faulted(true);
                return Err(rollback);
            }
            return Err(error);
        }
        Ok(mapped)
    }

    #[cfg(any(test, feature = "host-test"))]
    #[doc(hidden)]
    pub fn save(&self) -> VgicResult {
        self.save_with_ppi_levels([]).map(|_| ())
    }

    #[cfg(any(test, feature = "host-test"))]
    #[doc(hidden)]
    pub fn save_with_ppi_levels<const N: usize>(
        &self,
        levels: [(PpiId, bool); N],
    ) -> VgicResult<[InterruptState; N]> {
        self.save_inner(None, Some(levels))
    }

    fn save_inner<const N: usize>(
        &self,
        mapping: Option<LocalMapping>,
        levels: Option<[(PpiId, bool); N]>,
    ) -> VgicResult<[InterruptState; N]> {
        let mut saved = self
            .controller
            .delivery(self.vcpu, "save CPU interface")
            .and_then(|delivery| {
                if delivery.state.phase == CpuInterfacePhase::Loaded {
                    Ok(delivery.state.cpu_interface().snapshot())
                } else {
                    Err(LoadPathFailure::NativeState {
                        vcpu: self.vcpu.raw(),
                        intid: None,
                        operation: "save CPU interface",
                        reason: "the CPU interface has no live entry",
                    })
                }
            })
            .map_err(LoadPathFailure::into_vgic_error)?;
        if let Some(mapping) = &mapping {
            saved.list_registers_mut()[mapping.index] = Some(mapping.hardware);
        }
        let save_result = backend_result(
            self.controller
                .inner
                .backend
                .save_cpu_interface_snapshot(self.vcpu, &mut saved),
        );
        if let Err(error) = save_result {
            let reset =
                backend_result(self.controller.inner.backend.reset_cpu_interface(self.vcpu));
            self.mark_faulted(reset.is_err());
            reset?;
            return Err(error);
        }
        if let Some(mapping) = mapping
            && let Some(live) = &mut saved.list_registers_mut()[mapping.index]
        {
            let state = live.state();
            *live = mapping.software;
            live.set_state(state);
        }
        // The batch lives on the stack, so the merge below never reaches the
        // allocator while raw state is locked.
        let mut retirements = RetirementBatch::new();
        let (fold, retiring) = {
            let mut delivery = self
                .controller
                .delivery(self.vcpu, "fold CPU interface")
                .map_err(LoadPathFailure::into_vgic_error)?;
            let fold = delivery.fold_snapshot(&mut saved, levels, &mut retirements);
            let retiring = !retirements.is_empty();
            delivery.state.phase = if fold.is_err() {
                CpuInterfacePhase::Faulted
            } else if retiring {
                CpuInterfacePhase::Retiring
            } else {
                CpuInterfacePhase::Idle
            };
            (fold, retiring)
        };
        let completion = self.apply_retirements(&mut retirements);
        if let Err(error) = completion {
            let mut delivery = self
                .controller
                .delivery(self.vcpu, "retain failed retirements")
                .map_err(LoadPathFailure::into_vgic_error)?;
            delivery.state.fault_retirements = Some(retirements);
            delivery.state.phase = CpuInterfacePhase::Faulted;
            return Err(error);
        }
        let (samples, observation) = fold.map_err(LoadPathFailure::into_vgic_error)?;
        if retiring {
            self.controller
                .local_state(self.vcpu, "close CPU interface retirement")?
                .phase = CpuInterfacePhase::Idle;
        }
        samples.map_err(LoadPathFailure::into_vgic_error)?;
        Ok(observation)
    }

    #[cfg(any(test, feature = "host-test"))]
    /// Harvests completed LRs, refills software pending work, and reloads ICH state.
    pub fn synchronize(&self) -> VgicResult {
        let mut saved = self
            .controller
            .local_state(self.vcpu, "snapshot CPU interface")?
            .cpu_interface()
            .snapshot();
        backend_result(
            self.controller
                .inner
                .backend
                .save_cpu_interface_snapshot(self.vcpu, &mut saved),
        )?;
        let mut retirements = RetirementBatch::new();
        self.controller
            .delivery(self.vcpu, "synchronize CPU interface")
            .and_then(|mut delivery| delivery.merge_snapshot(&mut saved, &mut retirements))
            .map_err(LoadPathFailure::into_vgic_error)?;
        self.apply_retirements(&mut retirements)?;
        let state = self
            .controller
            .delivery(self.vcpu, "refill CPU interface")
            .and_then(|mut delivery| delivery.refill_snapshot())
            .map_err(LoadPathFailure::into_vgic_error)?;
        backend_result(
            self.controller
                .inner
                .backend
                .load_cpu_interface_snapshot(self.vcpu, &state),
        )?;
        Ok(())
    }

    #[cfg(any(test, feature = "host-test"))]
    /// Applies one trapped guest deactivation to this vCPU's interrupt state.
    ///
    /// This operation is separate from interrupt injection: it consumes an
    /// architectural CPU-interface action and preserves whether the active
    /// delivery is software-owned or backed by an assigned physical IRQ.
    pub fn deactivate(&self, intid: IntId) -> VgicResult {
        let saved = self
            .controller
            .delivery(self.vcpu, "deactivate virtual interrupt")
            .and_then(|delivery| {
                if delivery.state.phase == CpuInterfacePhase::Loaded {
                    Ok(delivery.state.cpu_interface().snapshot())
                } else {
                    Err(LoadPathFailure::CpuInterfaceNotLoaded {
                        vcpu: self.vcpu,
                        intid,
                        operation: "deactivate virtual interrupt",
                    })
                }
            });
        let mut saved = saved.map_err(LoadPathFailure::into_vgic_error)?;

        // TDIR can exit immediately after hardware changes an LR from Pending
        // to Active. Harvest ICH state here so this architectural operation
        // never depends on an outer run loop having synchronized first.
        backend_result(
            self.controller
                .inner
                .backend
                .save_cpu_interface_snapshot(self.vcpu, &mut saved),
        )?;
        let mut retirements = RetirementBatch::new();
        let result = self
            .controller
            .delivery(self.vcpu, "deactivate virtual interrupt")
            .and_then(|mut delivery| {
                delivery.merge_snapshot(&mut saved, &mut retirements)?;
                if let Some(retired) = delivery.deactivate(intid)? {
                    retirements.push(retired);
                }
                Ok(())
            });
        result.map_err(LoadPathFailure::into_vgic_error)?;
        self.apply_retirements(&mut retirements)?;
        let state = self
            .controller
            .delivery(self.vcpu, "refill CPU interface")
            .and_then(|mut delivery| delivery.refill_snapshot())
            .map_err(LoadPathFailure::into_vgic_error)?;
        backend_result(
            self.controller
                .inner
                .backend
                .load_cpu_interface_snapshot(self.vcpu, &state),
        )?;
        Ok(())
    }

    /// Applies a trapped DIR after the run loop has already saved ICH state.
    pub fn deactivate_saved(&self, intid: IntId) -> VgicResult {
        self.controller.retire_saved_interrupt(
            self.vcpu,
            intid,
            "deactivate saved virtual interrupt",
            |delivery| delivery.deactivate(intid),
        )
    }

    /// Sends a trapped ICC_SGI1R_EL1 request from this vCPU.
    pub fn write_sgi1r(&self, value: u64) -> VgicResult {
        self.controller.write_sgi1r(self.vcpu, value)
    }

    /// Reads the common guest ICC control register from saved state.
    pub fn read_icc_control(&self) -> VgicResult<u64> {
        Ok(self
            .controller
            .local_state(self.vcpu, "read ICC_CTLR_EL1")?
            .cpu_interface()
            .icc_control())
    }

    /// Writes the common guest ICC control register in saved state.
    pub fn write_icc_control(&self, value: u64) -> VgicResult {
        self.controller
            .local_state(self.vcpu, "write ICC_CTLR_EL1")?
            .cpu_interface_mut()
            .set_icc_control(value);
        Ok(())
    }

    /// Reads the guest virtual priority mask from saved state.
    pub fn read_icc_priority_mask(&self) -> VgicResult<u64> {
        Ok(u64::from(
            self.controller
                .local_state(self.vcpu, "read ICC_PMR_EL1")?
                .cpu_interface()
                .icc_priority_mask(),
        ))
    }

    /// Writes the guest virtual priority mask in saved state.
    pub fn write_icc_priority_mask(&self, value: u64) -> VgicResult {
        self.controller
            .local_state(self.vcpu, "write ICC_PMR_EL1")?
            .cpu_interface_mut()
            .set_icc_priority_mask(value as u8);
        Ok(())
    }

    /// Reads the virtual running priority from saved LR state.
    pub fn read_icc_running_priority(&self) -> VgicResult<u64> {
        Ok(u64::from(
            self.controller
                .local_state(self.vcpu, "read ICC_RPR_EL1")?
                .cpu_interface()
                .icc_running_priority()
                .raw(),
        ))
    }

    /// Returns a snapshot useful to checked architecture adapters and tests.
    pub fn cpu_interface_snapshot(&self) -> VgicResult<CpuInterfaceState> {
        Ok(self
            .controller
            .local_state(self.vcpu, "snapshot CPU interface")?
            .cpu_interface()
            .clone())
    }

    /// Returns whether this vCPU has a pending delivery ready for guest entry.
    pub fn has_pending_interrupt(&self) -> VgicResult<bool> {
        self.controller.has_pending_interrupt(self.vcpu)
    }

    /// Runs the backend callbacks of one reserved retirement batch.
    ///
    /// Called only after every canonical raw guard is released, so device
    /// callbacks and wakes never execute under raw state.
    /// Checks guest interrupt signalling before a trapped WFI may sleep.
    pub fn wfi_wakeup_pending(&self) -> VgicResult<bool> {
        let state = self
            .controller
            .local_state(self.vcpu, "check WFI interrupt wakeup")?;
        let interface = state.cpu_interface();
        let (enabled, mask) = match self.controller.inner.backend.capabilities().host_version() {
            HostGicVersion::V2 => (
                interface.v2_enabled() && self.controller.inner.distributor.enabled(),
                interface.v2_priority_mask(),
            ),
            HostGicVersion::V3 => (
                interface.guest_group_enabled(),
                crate::Priority::new(interface.icc_priority_mask()),
            ),
        };
        Ok(enabled && state.highest_pending(mask).is_some())
    }

    fn apply_retirements(&self, retirements: &mut RetirementBatch) -> VgicResult {
        retirements.complete(|retirement| self.controller.apply_retirement(self.vcpu, retirement))
    }
}

fn map_local_ppi(
    state: &mut CpuInterfaceSnapshot,
    guest: PpiId,
    host: PpiId,
) -> Option<LocalMapping> {
    // Split deactivation requires the trapped DIR path. Keep it software
    // backed, as well as pending work already folded into an active LR.
    if state.icc_control() != 0 {
        return None;
    }
    for (index, slot) in state.list_registers_mut().iter_mut().enumerate() {
        let Some(software) = *slot else {
            continue;
        };
        if software.intid() != IntId::Ppi(guest)
            || software.backing() != ListRegisterBacking::Software
            || !software.maintenance_on_eoi()
            || software.state() != InterruptState::Pending
        {
            continue;
        }
        let hardware = ListRegisterState::new_physical(
            software.intid(),
            software.priority(),
            software.state(),
            PhysicalIrqId::new(u64::from(host.raw())),
        );
        *slot = Some(hardware);
        return Some(LocalMapping {
            index,
            software,
            hardware,
        });
    }
    None
}
